import assert from 'node:assert/strict';
import fs from 'node:fs';
import { STATUS_CODES } from 'node:http';
import path from 'node:path';
import {
  abortableDelay,
  getPageUrlIpcCount,
  isTestAbortedError,
  pageUrlListenerCount,
  isPlayRightRpcError,
  PlayRightRpcError,
  refreshPageUrls,
} from './ipc.ts';
import { hasActiveApiCallTracking, trackApiCall } from './apiCall.ts';
import {
  isLocatorLike,
  LocatorImpl,
  MAX_SCREENSHOT_STYLE_BYTES,
  toStringMatcher,
} from './locator.ts';
import type { PageImpl } from './page.ts';
import { isPageBrand, sanitizeForFilePath } from './utils.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import type {
  AccessibilityAuditOptions,
  AriaRole,
  AriaSnapshotOptions,
  Locator,
  Page,
  PerformanceBudget,
  SecurityAuditOptions,
  StringMatcherPayload,
  TestInfo,
  TimeoutOption,
  VisualDiffOptions,
} from './types.ts';

export interface ActiveExpectContext {
  testInfo: TestInfo;
  engine: string;
  updateSnapshots: boolean;
  defaultExpectTimeout: number;
  snapshotDir: string;
  hasSnapshotPathTemplate?: boolean;
  defaultToPass?: { timeout?: number; intervals?: number[] };
  defaultVisualOpts?: {
    threshold?: number;
    maxDiffPixels?: number;
    maxDiffPixelRatio?: number;
  };
  lastFailedLocator?: string;
  lastExpected?: string;
  lastActual?: string;
  lastDiffPaths?: { expected: string; actual: string; diff?: string };
  lastNearMatches?: Array<{
    ref_id: number;
    role: string;
    name: string;
    test_id?: string;
    placeholder?: string;
  }>;
  softErrors?: Error[];
  screenshotSeq?: number;
  snapshotSeq?: number;
  ariaSnapshotSeq?: number;
}

export function setActiveExpectContext(ctx: ActiveExpectContext | null): void {
  (globalThis as Record<string, unknown>).__playrightExpectContext = ctx;
}

export function getActiveExpectContext(): ActiveExpectContext | null {
  return ((globalThis as Record<string, unknown>).__playrightExpectContext as ActiveExpectContext | null | undefined) ?? null;
}

function clearTransientErrorMeta(ctx: ActiveExpectContext | null): void {
  if (!ctx) return;
  ctx.lastFailedLocator = undefined;
  ctx.lastExpected = undefined;
  ctx.lastActual = undefined;
  ctx.lastDiffPaths = undefined;
  ctx.lastNearMatches = undefined;
}

function enrichErrorWithLocator(err: unknown, loc?: LocatorImpl): void {
  if (!loc?.customDescription || !(err instanceof Error) || isTestAbortedError(err)) return;
  if (err.message.includes(loc.customDescription)) return;
  const orig = err.message;
  const enriched = `${orig}\nLocator: ${loc.toString()}`;
  err.message = enriched;
  if (typeof err.stack === 'string') {
    const idx = err.stack.indexOf(orig);
    if (idx >= 0) {
      err.stack = `${err.stack.slice(0, idx)}${enriched}${err.stack.slice(idx + orig.length)}`;
    }
  }
}

function recordErrorMeta(err: unknown, locatorDesc?: string, loc?: LocatorImpl): never {
  enrichErrorWithLocator(err, loc);
  const ctx = getActiveExpectContext();
  if (ctx) {
    if (locatorDesc) {
      ctx.lastFailedLocator = locatorDesc;
    }
    if (isPlayRightRpcError(err)) {
      const rpc = err;
      if (rpc.expected !== undefined) ctx.lastExpected = rpc.expected;
      if (rpc.actual !== undefined) ctx.lastActual = rpc.actual;
      if (rpc.nearMatches) ctx.lastNearMatches = rpc.nearMatches;
      if (rpc.code === 'VISUAL_DIFF_FAILED' && rpc.expected && rpc.actual) {
        ctx.lastDiffPaths = {
          expected: rpc.expected,
          actual: rpc.actual,
          diff: rpc.snapshotPath,
        };
      }
    }
  }
  throw err;
}

function handleSoftOrThrow(err: unknown, soft: boolean): never | void {
  const ctx = getActiveExpectContext();
  // The test was stopped: that is not an assertion result, soft or not.
  if (isTestAbortedError(err)) throw err;
  if (soft && ctx) {
    if (!ctx.softErrors) ctx.softErrors = [];
    ctx.softErrors.push(err instanceof Error ? err : new Error(String(err)));
    return;
  }
  throw err;
}

/** Page-side: share of the element's box that lies inside the viewport and is not clipped. */
const VIEWPORT_RATIO_FN = `(el) => new Promise((resolve) => {
  const byRect = () => {
    const r = el.getBoundingClientRect();
    const area = r.width * r.height;
    if (!(area > 0)) return 0;
    const w = Math.min(r.right, window.innerWidth) - Math.max(r.left, 0);
    const h = Math.min(r.bottom, window.innerHeight) - Math.max(r.top, 0);
    return w > 0 && h > 0 ? (w * h) / area : 0;
  };
  // IntersectionObserver also accounts for clipping ancestors, but needs a rendered frame;
  // fall back to plain geometry when none is produced.
  let done = false;
  const finish = (v) => { if (!done) { done = true; resolve(v); } };
  try {
    const io = new IntersectionObserver((entries) => {
      io.disconnect();
      finish(entries[entries.length - 1].intersectionRatio);
    });
    io.observe(el);
  } catch (_) {
    finish(byRect());
  }
  setTimeout(() => finish(byRect()), 150);
})`;

/**
 * `toEqual` as Jest defines it: values are compared recursively without coercion (`1` is not
 * `'1'`), properties holding `undefined` are ignored, and object types are not compared.
 */
function recursiveEquals(
  a: unknown,
  b: unknown,
  seen = new Map<object, object>(),
  strict = false
): boolean {
  // An asymmetric matcher (`expect.any(Number)`…) on either side decides by itself.
  const asym = asymmetricResult(a, b);
  if (asym !== undefined) return asym;
  // `Object.is` for primitives, as Jest: NaN equals NaN, and 0 is not -0.
  if (typeof a === 'number' && typeof b === 'number') return Object.is(a, b);
  if (a === b) return true;
  if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') return false;
  if (seen.get(a) === b) return true;
  seen.set(a, b);
  if (a instanceof Date || b instanceof Date) {
    return a instanceof Date && b instanceof Date && a.getTime() === b.getTime();
  }
  if (a instanceof RegExp || b instanceof RegExp) {
    return a instanceof RegExp && b instanceof RegExp && a.source === b.source && a.flags === b.flags;
  }
  if (a instanceof Error || b instanceof Error) {
    return a instanceof Error && b instanceof Error && a.message === b.message && a.name === b.name;
  }
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    return a.every((item, i) => recursiveEquals(item, b[i], seen, strict));
  }
  if (a instanceof Map || b instanceof Map || a instanceof Set || b instanceof Set) {
    try {
      assert.deepStrictEqual(a, b);
      return true;
    } catch {
      return false;
    }
  }
  if (ArrayBuffer.isView(a) || ArrayBuffer.isView(b)) {
    if (!ArrayBuffer.isView(a) || !ArrayBuffer.isView(b)) return false;
    const x = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
    const y = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
    return x.length === y.length && x.every((v, i) => v === y[i]);
  }
  // `toStrictEqual` (with matchers inside): types and `undefined` properties count.
  if (strict && Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false;
  const defined = (o: object) =>
    Object.keys(o).filter((k) => strict || (o as Record<string, unknown>)[k] !== undefined);
  const ka = defined(a);
  const kb = new Set(defined(b));
  if (ka.length !== kb.size) return false;
  return ka.every(
    (k) =>
      kb.has(k) &&
      recursiveEquals(
        (a as Record<string, unknown>)[k],
        (b as Record<string, unknown>)[k],
        seen,
        strict
      )
  );
}

// ---- Asymmetric matchers (`expect.any`, `expect.objectContaining`…). ----
// Same semantics as Jest's `asymmetricMatchers` (MIT License, as bundled by Playwright 1.65.2
// `expect`), reimplemented here; verdicts checked against Playwright 1.65.2.

const ASYMMETRIC_MATCHER = Symbol.for('jest.asymmetricMatcher');

interface AsymmetricLike {
  asymmetricMatch(other: unknown): boolean;
  toString(): string;
}

/** Duck-typed (the SDK may be loaded twice: worker bundle and spec import). */
function isAsymmetric(v: unknown): v is AsymmetricLike {
  return (
    !!v &&
    typeof v === 'object' &&
    typeof (v as { asymmetricMatch?: unknown }).asymmetricMatch === 'function'
  );
}

/** Jest's rule: one side a matcher decides; both or neither: regular equality. */
function asymmetricResult(a: unknown, b: unknown): boolean | undefined {
  const isA = isAsymmetric(a);
  const isB = isAsymmetric(b);
  if (isA && isB) return undefined;
  if (isA) return a.asymmetricMatch(b);
  if (isB) return b.asymmetricMatch(a);
  return undefined;
}

function containsAsymmetric(v: unknown, seen = new Set<object>()): boolean {
  if (isAsymmetric(v)) return true;
  if (!v || typeof v !== 'object' || seen.has(v)) return false;
  seen.add(v);
  return Object.values(v).some((x) => containsAsymmetric(x, seen));
}

function hasProperty(obj: unknown, prop: string): boolean {
  if (obj === null || obj === undefined) return false;
  if (Object.prototype.hasOwnProperty.call(obj, prop)) return true;
  return hasProperty(Object.getPrototypeOf(obj), prop);
}

/**
 * Splits a Jest/Playwright property path (`'a.b[0]["c.d"]'` or `['a', 'b', 0, 'c.d']`)
 * into literal key segments. Array elements are never split on dots or brackets.
 */
function parsePropertyPath(propertyPath: string | Array<string | number>): string[] {
  if (Array.isArray(propertyPath)) {
    return propertyPath.map((segment) => String(segment));
  }
  const parts: string[] = [];
  let i = 0;
  const len = propertyPath.length;
  while (i < len) {
    if (propertyPath[i] === '.') {
      i++;
      continue;
    }
    if (propertyPath[i] === '[') {
      i++;
      if (i < len && (propertyPath[i] === '"' || propertyPath[i] === "'")) {
        const quote = propertyPath[i++];
        let segment = '';
        while (i < len && propertyPath[i] !== quote) {
          if (propertyPath[i] === '\\' && i + 1 < len) {
            i++;
          }
          segment += propertyPath[i++];
        }
        if (i < len && propertyPath[i] === quote) i++;
        if (i < len && propertyPath[i] === ']') i++;
        parts.push(segment);
      } else {
        let segment = '';
        while (i < len && propertyPath[i] !== ']') {
          segment += propertyPath[i++];
        }
        if (i < len && propertyPath[i] === ']') i++;
        parts.push(segment);
      }
    } else {
      let segment = '';
      while (i < len && propertyPath[i] !== '.' && propertyPath[i] !== '[') {
        segment += propertyPath[i++];
      }
      parts.push(segment);
    }
  }
  return parts;
}

function getPropertyPath(
  obj: unknown,
  segments: string[]
): { hasEndProp: boolean; value: unknown; traversedPath: string[] } {
  if (segments.length === 0) {
    return { hasEndProp: false, value: undefined, traversedPath: [] };
  }
  let cur: unknown = obj;
  const traversedPath: string[] = [];
  for (let i = 0; i < segments.length; i++) {
    if (cur === null || cur === undefined) {
      return { hasEndProp: false, value: undefined, traversedPath };
    }
    const seg = segments[i];
    if (!hasProperty(cur, seg)) {
      return { hasEndProp: false, value: undefined, traversedPath };
    }
    traversedPath.push(seg);
    cur = (cur as Record<string, unknown>)[seg];
  }
  return { hasEndProp: true, value: cur, traversedPath };
}

abstract class AsymmetricMatcher<T> implements AsymmetricLike {
  readonly $$typeof = ASYMMETRIC_MATCHER;
  readonly sample: T;
  readonly inverse: boolean;
  constructor(sample: T, inverse = false) {
    this.sample = sample;
    this.inverse = inverse;
  }
  abstract asymmetricMatch(other: unknown): boolean;
  /** Jest's printed name, e.g. `StringContaining`. */
  abstract toString(): string;
  /** Printed form with the sample, as in Jest's failure messages. */
  describe(): string {
    return `${this.toString()} ${fmtValue(this.sample)}`;
  }
}

class AnyMatcher extends AsymmetricMatcher<unknown> {
  constructor(sample: unknown) {
    if (typeof sample === 'undefined') {
      throw new TypeError(
        'any() expects to be passed a constructor function. Please pass one or use anything() to match any object.'
      );
    }
    super(sample);
  }
  asymmetricMatch(other: unknown): boolean {
    const s = this.sample;
    if (s === String) return typeof other === 'string' || other instanceof String;
    if (s === Number) return typeof other === 'number' || other instanceof Number;
    if (s === Function) return typeof other === 'function' || other instanceof Function;
    if (s === Boolean) return typeof other === 'boolean' || other instanceof Boolean;
    if (s === BigInt) return typeof other === 'bigint' || other instanceof BigInt;
    if (s === Symbol) return typeof other === 'symbol' || other instanceof Symbol;
    if (s === Object) return typeof other === 'object';
    return typeof s === 'function' && other instanceof (s as new (...args: unknown[]) => unknown);
  }
  toString(): string {
    return 'Any';
  }
  describe(): string {
    return `Any<${(this.sample as { name?: string }).name || 'Function'}>`;
  }
}

class AnythingMatcher extends AsymmetricMatcher<void> {
  constructor() {
    super(undefined);
  }
  asymmetricMatch(other: unknown): boolean {
    return other !== null && other !== undefined;
  }
  toString(): string {
    return 'Anything';
  }
  describe(): string {
    return 'Anything';
  }
}

class ObjectContainingMatcher extends AsymmetricMatcher<Record<string, unknown>> {
  asymmetricMatch(other: unknown): boolean {
    if (typeof this.sample !== 'object' || this.sample === null) {
      throw new Error(
        `You must provide an object to ${this.toString()}, not '${typeof this.sample}'.`
      );
    }
    let result = true;
    for (const prop in this.sample) {
      if (
        !hasProperty(other, prop) ||
        !recursiveEquals(this.sample[prop], (other as Record<string, unknown>)[prop])
      ) {
        result = false;
        break;
      }
    }
    return this.inverse ? !result : result;
  }
  toString(): string {
    return `Object${this.inverse ? 'Not' : ''}Containing`;
  }
}

class ArrayContainingMatcher extends AsymmetricMatcher<unknown[]> {
  asymmetricMatch(other: unknown): boolean {
    if (!Array.isArray(this.sample)) {
      throw new Error(
        `You must provide an array to ${this.toString()}, not '${typeof this.sample}'.`
      );
    }
    const result =
      this.sample.length === 0 ||
      (Array.isArray(other) &&
        this.sample.every((item) => other.some((another) => recursiveEquals(item, another))));
    return this.inverse ? !result : result;
  }
  toString(): string {
    return `Array${this.inverse ? 'Not' : ''}Containing`;
  }
}

class StringContainingMatcher extends AsymmetricMatcher<string> {
  constructor(sample: string, inverse = false) {
    if (typeof sample !== 'string') throw new Error('Expected is not a string');
    super(sample, inverse);
  }
  asymmetricMatch(other: unknown): boolean {
    const result = typeof other === 'string' && other.includes(this.sample);
    return this.inverse ? !result : result;
  }
  toString(): string {
    return `String${this.inverse ? 'Not' : ''}Containing`;
  }
}

class StringMatchingMatcher extends AsymmetricMatcher<RegExp> {
  constructor(sample: string | RegExp, inverse = false) {
    if (typeof sample !== 'string' && !(sample instanceof RegExp)) {
      throw new Error('Expected is not a String or a RegExp');
    }
    super(new RegExp(sample), inverse);
  }
  asymmetricMatch(other: unknown): boolean {
    this.sample.lastIndex = 0;
    const result = typeof other === 'string' && this.sample.test(other);
    return this.inverse ? !result : result;
  }
  toString(): string {
    return `String${this.inverse ? 'Not' : ''}Matching`;
  }
}

/**
 * Jest's closeness rule, shared by `toBeCloseTo` and `expect.closeTo`: ±Infinity is close to
 * itself, otherwise `|expected - received| < 10^-precision / 2`.
 */
function closeTo(expected: number, received: number, precision: number) {
  if (received === expected && Math.abs(received) === Infinity) {
    return { pass: true, receivedDiff: 0, expectedDiff: 0 };
  }
  const expectedDiff = Math.pow(10, -precision) / 2;
  const receivedDiff = Math.abs(expected - received);
  return { pass: receivedDiff < expectedDiff, receivedDiff, expectedDiff };
}

class CloseToMatcher extends AsymmetricMatcher<number> {
  readonly precision: number;
  constructor(sample: number, precision = 2, inverse = false) {
    if (typeof sample !== 'number') throw new Error('Expected is not a Number');
    if (typeof precision !== 'number') throw new Error('Precision is not a Number');
    super(sample, inverse);
    this.precision = precision;
  }
  asymmetricMatch(other: unknown): boolean {
    if (typeof other !== 'number') return false;
    const result = closeTo(this.sample, other, this.precision).pass;
    return this.inverse ? !result : result;
  }
  toString(): string {
    return `Number${this.inverse ? 'Not' : ''}CloseTo`;
  }
  describe(): string {
    return `${this.toString()} ${this.sample} (${this.precision} digit${this.precision === 1 ? '' : 's'})`;
  }
}

const asymmetricFactories = {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  any: (sample: unknown): any => new AnyMatcher(sample),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  anything: (): any => new AnythingMatcher(),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  objectContaining: (sample: Record<string, unknown>): any => new ObjectContainingMatcher(sample),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  arrayContaining: (sample: unknown[]): any => new ArrayContainingMatcher(sample),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  stringContaining: (sample: string): any => new StringContainingMatcher(sample),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  stringMatching: (sample: string | RegExp): any => new StringMatchingMatcher(sample),
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  closeTo: (sample: number, precision?: number): any => new CloseToMatcher(sample, precision),
  not: {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    objectContaining: (sample: Record<string, unknown>): any =>
      new ObjectContainingMatcher(sample, true),
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    arrayContaining: (sample: unknown[]): any => new ArrayContainingMatcher(sample, true),
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    stringContaining: (sample: string): any => new StringContainingMatcher(sample, true),
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    stringMatching: (sample: string | RegExp): any => new StringMatchingMatcher(sample, true),
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    closeTo: (sample: number, precision?: number): any =>
      new CloseToMatcher(sample, precision, true),
  },
};

/** Subset match used by `toMatchObject`: every expected key must be present and match. */
function matchesObjectSubset(actual: unknown, expected: unknown): boolean {
  const asym = asymmetricResult(actual, expected);
  if (asym !== undefined) return asym;
  if (expected instanceof RegExp) {
    // Like Jest: a RegExp is compared as a value (use `expect.stringMatching` to match text).
    return actual instanceof RegExp && actual.source === expected.source && actual.flags === expected.flags;
  }
  if (expected === null || typeof expected !== 'object') {
    return Object.is(actual, expected);
  }
  if (actual === null || typeof actual !== 'object') return false;
  if (expected instanceof Date) {
    return actual instanceof Date && actual.getTime() === expected.getTime();
  }
  if (Array.isArray(expected)) {
    return (
      Array.isArray(actual) &&
      actual.length === expected.length &&
      expected.every((item, i) => matchesObjectSubset(actual[i], item))
    );
  }
  return Object.keys(expected).every(
    (key) =>
      key in (actual as object) &&
      matchesObjectSubset(
        (actual as Record<string, unknown>)[key],
        (expected as Record<string, unknown>)[key]
      )
  );
}

function fmtValue(v: unknown): string {
  if (typeof v === 'string') return JSON.stringify(v);
  if (v instanceof RegExp) return String(v);
  if (v === undefined) return 'undefined';
  if (isAsymmetric(v)) return describeAsymmetric(v);
  try {
    if (containsAsymmetric(v)) {
      // Matchers nested in data print as Jest shows them (`{"n":Any<Number>}`).
      const shown: string[] = [];
      const json = JSON.stringify(v, (_k, x) => {
        if (!isAsymmetric(x)) return x;
        shown.push(describeAsymmetric(x));
        return `\u0001${shown.length - 1}\u0001`;
      });
      return json.replace(/"\\u0001(\d+)\\u0001"/g, (_m, i) => shown[Number(i)]);
    }
    return JSON.stringify(v) ?? String(v);
  } catch {
    return String(v);
  }
}

function describeAsymmetric(v: AsymmetricLike): string {
  const d = (v as { describe?: () => string }).describe;
  return typeof d === 'function' ? d.call(v) : v.toString();
}

let ariaTemplateMod: Promise<typeof import('./ariaTemplate.ts')> | null = null;
function loadAriaTemplate(): Promise<typeof import('./ariaTemplate.ts')> {
  return (ariaTemplateMod ??= import('./ariaTemplate.ts'));
}

/** The `assert_locator` payload for an inline `toMatchAriaSnapshot` template. */
async function ariaSnapshotAssertion(expected: string): Promise<unknown> {
  const { parseAriaTemplate, unshiftAriaTemplate } = await loadAriaTemplate();
  const source = unshiftAriaTemplate(expected);
  return { assert: 'to_match_aria_snapshot', template: parseAriaTemplate(source), expected: source };
}

function isDeepEqual(a: unknown, b: unknown, strict: boolean): boolean {
  if (!strict) return recursiveEquals(a, b);
  // `assert` knows nothing of asymmetric matchers: compare strictly ourselves then.
  if (containsAsymmetric(b) || containsAsymmetric(a)) {
    return recursiveEquals(a, b, new Map(), true);
  }
  try {
    assert.deepStrictEqual(a, b);
    return true;
  } catch {
    return false;
  }
}

function makePromiseAssertions(
  actual: unknown,
  mode: 'resolves' | 'rejects',
  pNegate: boolean,
  soft: boolean,
  customMatchers: CustomMatchers
): PromiseValueAssertions {
  const target: Record<string, unknown> = {};
  return new Proxy(target, {
    get(_t, prop) {
      if (prop === 'then') return undefined;
      if (prop === 'not') {
        return makePromiseAssertions(actual, mode, !pNegate, soft, customMatchers);
      }
      if (typeof prop !== 'string') return undefined;
      return async (...args: unknown[]) => {
        let settledVal: unknown;
        let didReject = false;
        try {
          settledVal = await actual;
        } catch (err) {
          didReject = true;
          settledVal = err;
        }
        if (mode === 'resolves' && didReject) {
          handleSoftOrThrow(
            new Error(
              `expect(promise).resolves.${prop}() failed: promise rejected with ${fmtValue(settledVal)}`
            ),
            soft
          );
          return;
        }
        if (mode === 'rejects' && !didReject) {
          handleSoftOrThrow(
            new Error(
              `expect(promise).rejects.${prop}() failed: promise resolved with ${fmtValue(settledVal)}`
            ),
            soft
          );
          return;
        }
        const subject =
          mode === 'rejects' && (prop === 'toThrow' || prop === 'toThrowError')
            ? () => {
                throw settledVal;
              }
            : settledVal;
        const inner = makeValueAssertions(
          subject,
          pNegate,
          soft,
          false,
          customMatchers
        ) as unknown as Record<string, unknown>;
        const fn = inner[prop];
        if (typeof fn !== 'function') {
          throw new TypeError(`expect(promise).${mode}.${prop} is not a function`);
        }
        await (fn as (...a: unknown[]) => unknown).apply(inner, args);
      };
    },
  }) as unknown as PromiseValueAssertions;
}

/** Resolves the `.aria.yml` snapshot file path using `testInfo.snapshotPath` (or the default snapshot dir). */
function resolveAriaSnapshotPath(name: string | undefined, ctx: ActiveExpectContext | null): string {
  let segments: string[];
  if (name !== undefined) {
    if (typeof name !== 'string' || !name.trim()) {
      throw new Error('toMatchAriaSnapshot() snapshot name must be a non-empty string');
    }
    const rawSegments = name.split(/[\\/]+/).filter(Boolean);
    if (rawSegments.length === 0) {
      throw new Error('toMatchAriaSnapshot() snapshot name must be a non-empty string');
    }
    const last = rawSegments[rawSegments.length - 1];
    if (!path.extname(last)) {
      rawSegments[rawSegments.length - 1] = `${last}.aria.yml`;
    }
    segments = rawSegments;
  } else {
    const seq = ctx ? (ctx.ariaSnapshotSeq = (ctx.ariaSnapshotSeq ?? 0) + 1) : 1;
    const baseTitle = ctx?.testInfo.titlePath.join('-') || 'snapshot';
    const safeBase = baseTitle.replace(/[^a-zA-Z0-9._-]+/g, '-');
    segments = [`${safeBase}-${seq}.aria.yml`];
  }
  if (typeof ctx?.testInfo.snapshotPath === 'function') {
    return ctx.testInfo.snapshotPath(...segments);
  }
  const specFile = ctx?.testInfo.file ?? path.join(process.cwd(), 'default.spec.ts');
  const specDir = path.dirname(specFile);
  const specBase = path.basename(specFile);
  const snapshotDir = ctx?.snapshotDir ?? '__screenshots__';
  return path.join(specDir, snapshotDir, specBase, ...segments);
}

export interface LocatorAssertions extends Omit<ValueAssertions, 'not' | 'resolves' | 'rejects'> {
  readonly not: LocatorAssertions;
  toBeVisible(options?: { visible?: boolean; timeout?: number }): Promise<void>;
  toBeHidden(options?: TimeoutOption): Promise<void>;
  toBeEnabled(options?: { enabled?: boolean; timeout?: number }): Promise<void>;
  toBeDisabled(options?: TimeoutOption): Promise<void>;
  toBeChecked(options?: { checked?: boolean; timeout?: number }): Promise<void>;
  toBeFocused(options?: TimeoutOption): Promise<void>;
  toHaveText(
    expected: string | RegExp | Array<string | RegExp>,
    options?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toContainText(
    expected: string | RegExp | Array<string | RegExp>,
    options?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toHaveValue(value: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveAttribute(name: string, options?: TimeoutOption): Promise<void>;
  toHaveAttribute(
    name: string,
    value: string | RegExp,
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toHaveClass(
    expected: string | RegExp | Array<string | RegExp>,
    options?: TimeoutOption
  ): Promise<void>;
  /** Element(s) contain every whitespace-separated CSS class in `expected` (Playwright 1.52+, #203). */
  toContainClass(expected: string | string[], options?: TimeoutOption): Promise<void>;
  toHaveCount(count: number, options?: TimeoutOption): Promise<void>;
  /** An `<input>` or `<textarea>` without a value, or an element without text content. */
  toBeEmpty(options?: TimeoutOption): Promise<void>;
  /** The locator matches an element in the DOM (`attached: false`: matches none). */
  toBeAttached(options?: { attached?: boolean; timeout?: number }): Promise<void>;
  /**
   * The element is neither disabled nor read-only (`editable: false`: one of them). Fails at once
   * on an element that cannot be edited at all, as in Playwright.
   */
  toBeEditable(options?: { editable?: boolean; timeout?: number }): Promise<void>;
  toHaveId(id: string | RegExp, options?: TimeoutOption): Promise<void>;
  /** Values of the selected options of a `<select multiple>`, in order. */
  toHaveValues(values: Array<string | RegExp>, options?: TimeoutOption): Promise<void>;
  toHaveAccessibleName(
    name: string | RegExp,
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  /** From `aria-describedby`, else `aria-description`, else `title`. */
  toHaveAccessibleDescription(
    description: string | RegExp,
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  /** From `aria-errormessage` when `aria-invalid` is truthy (non-false) and the target is visible. */
  toHaveAccessibleErrorMessage(
    errorMessage: string | RegExp,
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  /** Asserts that the element has the given explicit or implicit ARIA role. */
  toHaveRole(role: AriaRole, options?: TimeoutOption): Promise<void>;
  /** Compares a JavaScript property (`el[name]`) of the element using deep equality. */
  toHaveJSProperty(name: string, value: unknown, options?: TimeoutOption): Promise<void>;
  /**
   * Matches the element's accessibility tree against an inline YAML template or a `.aria.yml`
   * snapshot file (auto-created on first run, updated with `--update-snapshots`).
   */
  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
  toMatchAriaSnapshot(options?: AriaSnapshotOptions): Promise<void>;
  /** Passes when at least `ratio` (default: any part) of the element intersects the viewport. */
  toBeInViewport(options?: { ratio?: number; timeout?: number }): Promise<void>;
  /** Compares a computed CSS property (`getComputedStyle`) of the element. */
  toHaveCSS(name: string, value: string | RegExp, options?: TimeoutOption): Promise<void>;
  toMatchScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
  toHaveScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
  /** Runs PlayRight's built-in zero-dependency WCAG 2.1 accessibility audit on this locator subtree. */
  toPassAccessibilityAudit(options?: AccessibilityAuditOptions): Promise<void>;
}

export interface PageAssertions extends Omit<ValueAssertions, 'not' | 'resolves' | 'rejects'> {
  readonly not: PageAssertions;
  toHaveURL(
    urlOrRegExp: string | RegExp | ((url: URL) => boolean),
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toHaveTitle(titleOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  /** `toMatchAriaSnapshot` on the page's `<body>` (inline YAML template or `.aria.yml` snapshot file). */
  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
  toMatchAriaSnapshot(options?: AriaSnapshotOptions): Promise<void>;
  toMatchScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
  toHaveScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
  /** Runs PlayRight's built-in zero-dependency WCAG 2.1 accessibility audit on the page. */
  toPassAccessibilityAudit(options?: AccessibilityAuditOptions): Promise<void>;
  /** Collects browser Navigation/Paint/LCP/CLS/Resource metrics and checks them against `budget`. */
  toMeetPerformanceBudget(budget: PerformanceBudget): Promise<void>;
  /** Runs passive security & privacy checks (storage secrets, URL secrets, cookies, mixed content, target=_blank). */
  toPassSecurityAudit(options?: SecurityAuditOptions): Promise<void>;
}

export interface ValueAssertions {
  readonly not: ValueAssertions;
  readonly resolves: PromiseValueAssertions;
  readonly rejects: PromiseValueAssertions;
  toBe(expected: unknown): void;
  toEqual(expected: unknown): void;
  toStrictEqual(expected: unknown): void;
  toContain(expected: unknown): void;
  toMatch(expected: string | RegExp): void;
  toBeTruthy(): void;
  toBeFalsy(): void;
  toBeNull(): void;
  toBeUndefined(): void;
  toBeDefined(): void;
  /** Passes when the received value is `NaN` (`Number.isNaN(received)`). */
  toBeNaN(): void;
  /** Passes when `received instanceof expected`. */
  toBeInstanceOf(expected: unknown): void;
  toBeGreaterThan(n: number): void;
  toBeGreaterThanOrEqual(n: number): void;
  toBeLessThan(n: number): void;
  toBeLessThanOrEqual(n: number): void;
  /**
   * Compares floats: passes when `|expected - received| < 10^-numDigits / 2`. `numDigits`
   * defaults to 2. `Infinity` is close to `Infinity`, `-Infinity` to `-Infinity`.
   */
  toBeCloseTo(expected: number, numDigits?: number): void;
  toHaveLength(len: number): void;
  /**
   * Passes when the property at `keyPath` (dot/bracket path string or key segment array) exists
   * on the received value, and — when `value` is provided — deeply equals (`toEqual`) `value`.
   */
  toHaveProperty(keyPath: string | Array<string | number>, value?: unknown): void;
  /** Passes when every property of `expected` is found, recursively, in the actual value. */
  toMatchObject(expected: Record<string, unknown> | unknown[]): void;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrow(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): void;
  /** Alias for `toThrow`. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrowError(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): void;
  /** An item of the array (or any iterable) is deeply equal (`toEqual`) to `expected`. */
  toContainEqual(expected: unknown): void;
  /**
   * Compares a `string` or `Buffer`/`Uint8Array` against a snapshot file on disk.
   * Creates the baseline on first run (failing unless `--update-snapshots` is active).
   */
  toMatchSnapshot(
    name?: string | string[],
    options?: { maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number }
  ): void;
  toMatchSnapshot(
    options: { name?: string | string[]; maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number }
  ): void;
  /**
   * The response (`request.get()`, `page.goto()`…: anything with `ok()` and `status()`) has a
   * 2xx status. The failure lists the status and, for a text body, the start of the body.
   */
  toBeOK(): Promise<void>;
  /**
   * Calls the function until it stops throwing (`.not`: until it throws). `timeout` defaults to
   * 0, bounded by the test's own timeout only; `intervals` to `[100, 250, 500, 1000]` ms.
   */
  toPass(options?: { timeout?: number; intervals?: number[] }): Promise<void>;
}

export interface PollValueAssertions {
  readonly not: PollValueAssertions;
  toBe(expected: unknown): Promise<void>;
  toEqual(expected: unknown): Promise<void>;
  toStrictEqual(expected: unknown): Promise<void>;
  toContain(expected: unknown): Promise<void>;
  toMatch(expected: string | RegExp): Promise<void>;
  toBeTruthy(): Promise<void>;
  toBeFalsy(): Promise<void>;
  toBeNull(): Promise<void>;
  toBeUndefined(): Promise<void>;
  toBeDefined(): Promise<void>;
  toBeNaN(): Promise<void>;
  toBeInstanceOf(expected: unknown): Promise<void>;
  toBeGreaterThan(n: number): Promise<void>;
  toBeGreaterThanOrEqual(n: number): Promise<void>;
  toBeLessThan(n: number): Promise<void>;
  toBeLessThanOrEqual(n: number): Promise<void>;
  toBeCloseTo(expected: number, numDigits?: number): Promise<void>;
  toHaveLength(len: number): Promise<void>;
  toHaveProperty(keyPath: string | Array<string | number>, value?: unknown): Promise<void>;
  toMatchObject(expected: Record<string, unknown> | unknown[]): Promise<void>;
  toContainEqual(expected: unknown): Promise<void>;
}

export interface PromiseValueAssertions extends Omit<PollValueAssertions, 'not'> {
  readonly not: PromiseValueAssertions;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrow(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): Promise<void>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrowError(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): Promise<void>;
  toBeOK(): Promise<void>;
}

function makeLocatorAssertions(
  loc: LocatorImpl,
  negate: boolean,
  soft = false,
  customMatchers: CustomMatchers = {},
  configuredTimeout?: number
): LocatorAssertions {
  return attachCustomMatchers(
    new LocatorAssertionsImpl(loc, negate, soft, customMatchers, configuredTimeout),
    loc,
    negate,
    soft,
    false,
    customMatchers
  );
}

function makePageAssertions(
  page: PageImpl,
  negate: boolean,
  soft = false,
  customMatchers: CustomMatchers = {},
  configuredTimeout?: number
): PageAssertions {
  return attachCustomMatchers(
    new PageAssertionsImpl(page, negate, soft, customMatchers, configuredTimeout),
    page,
    negate,
    soft,
    false,
    customMatchers
  );
}

function makeValueAssertions(
  actual: unknown,
  negate: boolean,
  soft = false,
  inPoll = false,
  customMatchers: CustomMatchers = {},
  configuredTimeout?: number
): ValueAssertions {
  return attachCustomMatchers(
    new ValueAssertionsImpl(actual, negate, soft, inPoll, customMatchers, configuredTimeout),
    actual,
    negate,
    soft,
    inPoll,
    customMatchers
  );
}

class BaseValueAssertions implements Omit<ValueAssertions, 'not' | 'resolves' | 'rejects'> {
  protected readonly actual: unknown;
  protected readonly negate: boolean;
  protected readonly soft: boolean;
  protected readonly inPoll: boolean;
  protected readonly customMatchers: CustomMatchers;
  protected readonly configuredTimeout?: number;

  constructor(
    actual: unknown,
    negate: boolean,
    soft: boolean,
    inPoll: boolean,
    customMatchers: CustomMatchers,
    configuredTimeout?: number
  ) {
    this.actual = actual;
    this.negate = negate;
    this.soft = soft;
    this.inPoll = inPoll;
    this.customMatchers = customMatchers;
    this.configuredTimeout = configuredTimeout;
  }

  protected check(cond: boolean, message: string): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) {
      clearTransientErrorMeta(ctx);
    }
    const ok = this.negate ? !cond : cond;
    if (!ok) {
      if (ctx && !this.inPoll) {
        try {
          ctx.lastActual = JSON.stringify(this.actual);
        } catch {
          ctx.lastActual = String(this.actual);
        }
      }
      const err = new Error(this.negate ? `Expected NOT: ${message}` : message);
      handleSoftOrThrow(err, this.soft);
    }
  }

  /** Equality-style matchers: report expected and received as data, not buried in a diff. */
  protected equality(matcher: string, expected: unknown, equal: boolean): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    if (equal !== this.negate) return;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = `${this.negate ? 'not ' : ''}${fmtValue(expected)}`;
      ctx.lastActual = fmtValue(this.actual);
    }
    const err = new Error(
      `expect(received).${this.negate ? 'not.' : ''}${matcher}(expected)\n` +
        `Expected: ${this.negate ? 'not ' : ''}${fmtValue(expected)}\n` +
        `Received: ${fmtValue(this.actual)}`
    );
    handleSoftOrThrow(err, this.soft);
  }

  protected runToThrow(
    matcher: 'toThrow' | 'toThrowError',
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    expected?: string | RegExp | Error | (new (...args: any[]) => unknown)
  ): void {
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(getActiveExpectContext());
    if (typeof this.actual !== 'function') {
      handleSoftOrThrow(new Error(`expect(fn).${matcher}() requires a function`), this.soft);
      return;
    }
    let threw: unknown = undefined;
    let didThrow = false;
    try {
      (this.actual as () => unknown)();
    } catch (e) {
      didThrow = true;
      threw = e;
    }
    const matchesExpected = (errVal: unknown): boolean => {
      if (expected === undefined) return true;
      const msg = errVal instanceof Error ? errVal.message : String(errVal);
      if (expected instanceof RegExp) {
        expected.lastIndex = 0;
        return expected.test(msg);
      }
      if (typeof expected === 'function') {
        return errVal instanceof expected;
      }
      if (expected instanceof Error) {
        return (
          errVal instanceof (expected.constructor as new (...args: unknown[]) => unknown) &&
          msg.includes(expected.message)
        );
      }
      return msg.includes(String(expected));
    };
    if (!this.negate) {
      if (!didThrow) {
        handleSoftOrThrow(new Error('Expected function to throw, but it did not'), this.soft);
        return;
      }
      if (!matchesExpected(threw)) {
        const msg = threw instanceof Error ? threw.message : String(threw);
        handleSoftOrThrow(
          new Error(`Expected thrown error ${JSON.stringify(msg)} to match ${String(expected)}`),
          this.soft
        );
      }
    } else if (didThrow && matchesExpected(threw)) {
      handleSoftOrThrow(
        new Error(
          `Expected function not to throw matching ${expected ?? 'any'}, but threw ${String(threw)}`
        ),
        this.soft
      );
    }
  }

  toBe(expected: unknown): void {
    this.equality('toBe', expected, Object.is(this.actual, expected));
  }

  toEqual(expected: unknown): void {
    this.equality('toEqual', expected, isDeepEqual(this.actual, expected, false));
  }

  toStrictEqual(expected: unknown): void {
    this.equality('toStrictEqual', expected, isDeepEqual(this.actual, expected, true));
  }

  toMatchObject(expected: Record<string, unknown> | unknown[]): void {
    this.equality('toMatchObject', expected, matchesObjectSubset(this.actual, expected));
  }

  toContain(expected: unknown): void {
    const actual = this.actual;
    const has =
      typeof actual === 'string'
        ? actual.includes(String(expected))
        : Array.isArray(actual)
          ? actual.includes(expected)
          : actual instanceof Set
            ? actual.has(expected)
            : false;
    this.check(has, `Expected ${fmtValue(actual)} to contain ${fmtValue(expected)}`);
  }

  toMatch(expected: string | RegExp): void {
    const str = String(this.actual);
    let ok: boolean;
    if (expected instanceof RegExp) {
      expected.lastIndex = 0;
      ok = expected.test(str);
    } else {
      ok = str.includes(expected);
    }
    this.check(ok, `Expected ${JSON.stringify(str)} to match ${String(expected)}`);
  }

  toBeTruthy(): void {
    this.check(Boolean(this.actual), `Expected ${fmtValue(this.actual)} to be truthy`);
  }

  toBeFalsy(): void {
    this.check(!this.actual, `Expected ${fmtValue(this.actual)} to be falsy`);
  }

  toBeNull(): void {
    this.check(this.actual === null, `Expected ${fmtValue(this.actual)} to be null`);
  }

  toBeUndefined(): void {
    this.check(this.actual === undefined, `Expected ${fmtValue(this.actual)} to be undefined`);
  }

  toBeDefined(): void {
    this.check(this.actual !== undefined, 'Expected value to be defined');
  }

  toBeNaN(): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    const pass = Number.isNaN(this.actual);
    if (pass !== this.negate) return;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = this.negate ? 'not NaN' : 'NaN';
      ctx.lastActual = fmtValue(this.actual);
    }
    handleSoftOrThrow(
      new Error(
        `expect(received).${this.negate ? 'not.' : ''}toBeNaN()\n\n` +
          `Expected: ${this.negate ? 'not ' : ''}NaN\n` +
          `Received: ${fmtValue(this.actual)}`
      ),
      this.soft
    );
  }

  toBeInstanceOf(expected: unknown): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    const head = `expect(received).${this.negate ? 'not.' : ''}toBeInstanceOf(expected)`;
    if (typeof expected !== 'function') {
      const type =
        expected === null ? 'null' : Array.isArray(expected) ? 'array' : typeof expected;
      handleSoftOrThrow(
        new Error(
          `${head}\n\nMatcher error: expected value must be a prototype function\n\n` +
            (expected === null || expected === undefined ? '' : `Expected has type:  ${type}\n`) +
            `Expected has value: ${fmtValue(expected)}`
        ),
        this.soft
      );
      return;
    }
    let pass: boolean;
    try {
      pass = this.actual instanceof (expected as new (...args: unknown[]) => unknown);
    } catch (err) {
      handleSoftOrThrow(err, this.soft);
      return;
    }
    if (pass !== this.negate) return;
    const expectedName = (expected as { name?: string }).name || 'Function';
    const receivedCtorName =
      this.actual !== null &&
      this.actual !== undefined &&
      typeof (this.actual as { constructor?: { name?: string } }).constructor === 'function'
        ? (this.actual as { constructor: { name?: string } }).constructor.name || 'Function'
        : undefined;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = `${this.negate ? 'not ' : ''}${expectedName}`;
      ctx.lastActual = receivedCtorName ?? fmtValue(this.actual);
    }
    const receivedLine = receivedCtorName
      ? `Received constructor: ${receivedCtorName}`
      : `Received value: ${fmtValue(this.actual)}`;
    handleSoftOrThrow(
      new Error(
        `${head}\n\n` +
          `Expected constructor: ${this.negate ? 'not ' : ''}${expectedName}\n` +
          (this.negate ? '' : `${receivedLine}`)
      ),
      this.soft
    );
  }

  toBeGreaterThan(n: number): void {
    this.check(Number(this.actual) > n, `Expected ${this.actual} > ${n}`);
  }

  toBeGreaterThanOrEqual(n: number): void {
    this.check(Number(this.actual) >= n, `Expected ${this.actual} >= ${n}`);
  }

  toBeLessThan(n: number): void {
    this.check(Number(this.actual) < n, `Expected ${this.actual} < ${n}`);
  }

  toBeLessThanOrEqual(n: number): void {
    this.check(Number(this.actual) <= n, `Expected ${this.actual} <= ${n}`);
  }

  toBeCloseTo(expected: number, numDigits?: number): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    // `numDigits` in the API, "precision" in Jest's messages.
    const precision = numDigits ?? 2;
    const head =
      `expect(received).${this.negate ? 'not.' : ''}toBeCloseTo(expected` +
      `${numDigits === undefined ? '' : ', precision'})`;
    // Jest prints -0 as `-0`, other numbers as JavaScript does.
    const fmtNumber = (n: number) => (Object.is(n, -0) ? '-0' : String(n));
    for (const [name, value] of [
      ['received', this.actual],
      ['expected', expected],
    ] as const) {
      if (typeof value === 'number') continue;
      const label = name === 'received' ? 'Received' : 'Expected';
      const type = value === null ? 'null' : Array.isArray(value) ? 'array' : typeof value;
      handleSoftOrThrow(
        new Error(
          `${head}\n\nMatcher error: ${name} value must be a number\n\n` +
            (value === null || value === undefined ? '' : `${label} has type:  ${type}\n`) +
            `${label} has value: ${fmtValue(value)}`
        ),
        this.soft
      );
      return;
    }
    const received = this.actual as number;
    const { pass, receivedDiff, expectedDiff } = closeTo(expected, received, precision);
    if (pass !== this.negate) return;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = `${this.negate ? 'not ' : ''}${fmtNumber(expected)}`;
      ctx.lastActual = fmtNumber(received);
    }
    const receivedDiffStr = fmtNumber(receivedDiff);
    const expectedDiffStr = receivedDiffStr.includes('e')
      ? expectedDiff.toExponential(0)
      : precision >= 0 && precision < 20
        ? expectedDiff.toFixed(precision + 1)
        : fmtNumber(expectedDiff);
    const pad = this.negate ? '    ' : '';
    const diffs =
      `Expected precision:  ${pad}  ${precision}\n` +
      `Expected difference: ${this.negate ? 'not ' : ''}< ${expectedDiffStr}\n` +
      `Received difference: ${pad}  ${receivedDiffStr}`;
    const body = this.negate
      ? `Expected: not ${fmtNumber(expected)}\n` +
        (receivedDiff === 0 ? '' : `Received:     ${fmtNumber(received)}\n\n${diffs}`)
      : `Expected: ${fmtNumber(expected)}\nReceived: ${fmtNumber(received)}\n\n${diffs}`;
    handleSoftOrThrow(new Error(`${head}\n\n${body}`), this.soft);
  }

  toHaveLength(len: number): void {
    const actualLen = (this.actual as { length?: number })?.length;
    this.check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
  }

  toHaveProperty(keyPath: string | Array<string | number>, ...rest: unknown[]): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    const hasExpectedValue = rest.length > 0;
    const expectedValue = rest[0];
    const head =
      `expect(received).${this.negate ? 'not.' : ''}toHaveProperty(path` +
      `${hasExpectedValue ? ', value' : ''})`;
    if (typeof keyPath !== 'string' && !Array.isArray(keyPath)) {
      const type = keyPath === null ? 'null' : typeof keyPath;
      handleSoftOrThrow(
        new Error(
          `${head}\n\nMatcher error: expected path must be a string or array\n\n` +
            (keyPath === null || keyPath === undefined ? '' : `Expected has type:  ${type}\n`) +
            `Expected has value: ${fmtValue(keyPath)}`
        ),
        this.soft
      );
      return;
    }
    const segments = parsePropertyPath(keyPath);
    const { hasEndProp, value: propValue } = getPropertyPath(this.actual, segments);
    const pass = hasEndProp && (!hasExpectedValue || recursiveEquals(propValue, expectedValue));
    if (pass !== this.negate) return;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = hasExpectedValue
        ? `${this.negate ? 'not ' : ''}${fmtValue(keyPath)} = ${fmtValue(expectedValue)}`
        : `${this.negate ? 'not ' : ''}${fmtValue(keyPath)}`;
      ctx.lastActual = hasEndProp ? fmtValue(propValue) : fmtValue(this.actual);
    }
    const lines = [head, '', `Expected path: ${this.negate ? 'not ' : ''}${fmtValue(keyPath)}`];
    if (hasExpectedValue) {
      lines.push(`Expected value: ${this.negate ? 'not ' : ''}${fmtValue(expectedValue)}`);
    }
    if (hasEndProp) {
      lines.push(`Received value: ${fmtValue(propValue)}`);
    } else {
      lines.push(`Received value: ${fmtValue(this.actual)}`);
    }
    handleSoftOrThrow(new Error(lines.join('\n')), this.soft);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrow(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): void {
    this.runToThrow('toThrow', expected);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrowError(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): void {
    this.runToThrow('toThrowError', expected);
  }

  toContainEqual(expected: unknown): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    const head = `expect(received).${this.negate ? 'not.' : ''}toContainEqual(expected) // deep equality`;
    if (this.actual === null || this.actual === undefined) {
      handleSoftOrThrow(
        new Error(
          `${head}\n\nMatcher error: received value must not be null nor undefined\n\nReceived has value: ${fmtValue(this.actual)}`
        ),
        this.soft
      );
      return;
    }
    let items: unknown[];
    try {
      items = Array.from(this.actual as Iterable<unknown>);
    } catch {
      items = [];
    }
    const found = items.some((item) => recursiveEquals(item, expected));
    if (found !== this.negate) return;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = `${this.negate ? 'not ' : ''}${fmtValue(expected)}`;
      ctx.lastActual = fmtValue(this.actual);
    }
    handleSoftOrThrow(
      new Error(
        `${head}\n\nExpected value: ${this.negate ? 'not ' : ''}${fmtValue(expected)}\n` +
          `Received array: ${this.negate ? '    ' : ''}${fmtValue(this.actual instanceof Set ? [...this.actual] : this.actual)}`
      ),
      this.soft
    );
  }

  toMatchSnapshot(
    name?: string | string[],
    options?: { maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number }
  ): void;
  toMatchSnapshot(options: {
    name?: string | string[];
    maxDiffPixels?: number;
    maxDiffPixelRatio?: number;
    threshold?: number;
  }): void;
  toMatchSnapshot(
    nameOrOptions?:
      | string
      | string[]
      | {
          name?: string | string[];
          maxDiffPixels?: number;
          maxDiffPixelRatio?: number;
          threshold?: number;
        },
    _options?: { maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number }
  ): void {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    if (this.negate) {
      handleSoftOrThrow(
        new Error('expect(received).not.toMatchSnapshot() cannot be used with .not'),
        this.soft
      );
      return;
    }
    const actual = this.actual;
    const isStr = typeof actual === 'string';
    const isBin = Buffer.isBuffer(actual) || actual instanceof Uint8Array;
    if (!isStr && !isBin) {
      const type = actual === null ? 'null' : Array.isArray(actual) ? 'array' : typeof actual;
      handleSoftOrThrow(
        new Error(
          `expect(received).toMatchSnapshot()\n\nMatcher error: received value must be a string or Buffer\n\n` +
            (actual === null || actual === undefined ? '' : `Received has type:  ${type}\n`) +
            `Received has value: ${fmtValue(actual)}`
        ),
        this.soft
      );
      return;
    }
    let rawName: string | string[] | undefined;
    if (typeof nameOrOptions === 'string' || Array.isArray(nameOrOptions)) {
      rawName = nameOrOptions;
    } else if (nameOrOptions && typeof nameOrOptions === 'object') {
      rawName = nameOrOptions.name;
    }
    let segments: string[];
    if (typeof rawName === 'string' && rawName.length > 0) {
      segments = [rawName];
    } else if (Array.isArray(rawName) && rawName.length > 0) {
      segments = rawName;
    } else {
      const seq = ctx ? (ctx.snapshotSeq = (ctx.snapshotSeq ?? 0) + 1) : 1;
      const baseTitle = ctx?.testInfo.titlePath.join('-') || 'snapshot';
      const safeBase = baseTitle.replace(/[^a-zA-Z0-9._-]+/g, '-');
      const ext = isStr ? '.txt' : '.dat';
      segments = [`${safeBase}-${seq}${ext}`];
    }
    let snapshotPath: string;
    if (typeof ctx?.testInfo.snapshotPath === 'function') {
      snapshotPath = ctx.testInfo.snapshotPath(...segments);
    } else {
      const specFile = ctx?.testInfo.file ?? path.join(process.cwd(), 'default.spec.ts');
      const specDir = path.dirname(specFile);
      const specBase = path.basename(specFile);
      const snapshotDir = ctx?.snapshotDir ?? '__screenshots__';
      snapshotPath = path.join(specDir, snapshotDir, specBase, ...segments);
    }
    const actualBuf = isStr
      ? Buffer.from(actual as string, 'utf8')
      : Buffer.isBuffer(actual)
        ? actual
        : Buffer.from(actual.buffer, actual.byteOffset, actual.byteLength);

    if (!fs.existsSync(snapshotPath)) {
      fs.mkdirSync(path.dirname(snapshotPath), { recursive: true });
      fs.writeFileSync(snapshotPath, actualBuf);
      if (ctx?.updateSnapshots) {
        return;
      }
      handleSoftOrThrow(
        new Error(`A snapshot doesn't exist at ${snapshotPath}, writing actual.`),
        this.soft
      );
      return;
    }

    const expectedBuf = fs.readFileSync(snapshotPath);
    if (expectedBuf.equals(actualBuf)) {
      return;
    }
    if (ctx?.updateSnapshots) {
      fs.writeFileSync(snapshotPath, actualBuf);
      return;
    }
    if (isStr) {
      const expectedStr = expectedBuf.toString('utf8');
      if (ctx && !this.inPoll) {
        ctx.lastExpected = fmtValue(expectedStr);
        ctx.lastActual = fmtValue(actual);
      }
      handleSoftOrThrow(
        new Error(
          `expect(received).toMatchSnapshot(expected)\n\n` +
            `Snapshot comparison failed:\n` +
            `  Snapshot: ${snapshotPath}\n` +
            `Expected: ${fmtValue(expectedStr)}\n` +
            `Received: ${fmtValue(actual)}`
        ),
        this.soft
      );
    } else {
      if (ctx && !this.inPoll) {
        ctx.lastExpected = `Buffer(${expectedBuf.length} bytes)`;
        ctx.lastActual = `Buffer(${actualBuf.length} bytes)`;
      }
      handleSoftOrThrow(
        new Error(
          `expect(received).toMatchSnapshot(expected)\n\n` +
            `Snapshot comparison failed:\n` +
            `  Snapshot: ${snapshotPath}\n` +
            `  Expected: ${expectedBuf.length} bytes\n` +
            `  Received: ${actualBuf.length} bytes`
        ),
        this.soft
      );
    }
  }

  async toBeOK(): Promise<void> {
    const ctx = getActiveExpectContext();
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(ctx);
    const actual = this.actual;
    const response = actual as {
      ok?: () => boolean;
      status?: () => number;
      statusText?: () => string;
      url?: () => string;
      headers?: () => Record<string, string>;
      text?: () => Promise<string>;
    } | null;
    // Playwright accepts only an APIResponse (`request.get()`, `route.fetch()`), not the
    // page's network Response.
    if (
      !response ||
      typeof response !== 'object' ||
      (response as { _apiName?: string })._apiName !== 'APIResponse' ||
      typeof response.ok !== 'function' ||
      typeof response.status !== 'function'
    ) {
      const received =
        typeof actual === 'object' && actual !== null
          ? `${(actual as object).constructor?.name ?? 'Object'} ${fmtValue(actual)}`
          : String(actual);
      handleSoftOrThrow(
        new Error(`toBeOK can be only used with APIResponse object, was called with ${received}`),
        this.soft
      );
      return;
    }
    const ok = !!response.ok();
    if (ok !== this.negate) return;
    const status = response.status();
    const statusText =
      (typeof response.statusText === 'function' ? response.statusText() : '') ||
      HTTP_STATUS_TEXT[status] ||
      '';
    const url = typeof response.url === 'function' ? response.url() : '';
    let bodyText: string | null = null;
    const contentType = (() => {
      try {
        return response.headers?.()?.['content-type'] ?? '';
      } catch {
        return '';
      }
    })();
    if (contentType && isTextualMimeType(contentType) && typeof response.text === 'function') {
      try {
        bodyText = (await response.text()).substring(0, 1000);
      } catch {
        bodyText = null;
      }
    }
    const received = `${status}${statusText ? ` ${statusText}` : ''}`;
    if (ctx && !this.inPoll) {
      ctx.lastExpected = this.negate ? 'not OK (status outside 200-299)' : 'OK (status 200-299)';
      ctx.lastActual = received;
    }
    handleSoftOrThrow(
      new Error(
        `expect(response).${this.negate ? 'not.' : ''}toBeOK() failed\n\n` +
          `Call log:\n→ ${url}\n← ${received}` +
          (bodyText === null ? '' : `\n\nResponse text:\n${bodyText}`)
      ),
      this.soft
    );
  }

  async toPass(options?: { timeout?: number; intervals?: number[] }): Promise<void> {
    assertSupportedOptions('expect.toPass', options);
    if (!this.soft && !this.inPoll) clearTransientErrorMeta(getActiveExpectContext());
    if (typeof this.actual !== 'function') {
      handleSoftOrThrow(new Error('expect(fn).toPass() requires a function'), this.soft);
      return;
    }
    const defaults = getActiveExpectContext()?.defaultToPass;
    const timeout = options?.timeout ?? this.configuredTimeout ?? defaults?.timeout ?? 0;
    const intervals = options?.intervals ?? defaults?.intervals ?? [100, 250, 500, 1000];
    // `0`: no deadline of its own; the test's timeout stops the loop.
    const deadline = timeout > 0 ? Date.now() + timeout : Number.POSITIVE_INFINITY;
    let attempt = 0;
    let lastError: unknown;
    for (;;) {
      try {
        await (this.actual as () => unknown)();
        lastError = undefined;
        if (!this.negate) return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        lastError = err;
        if (this.negate) return;
      }
      if (Date.now() >= deadline) break;
      const wait = intervals[Math.min(attempt++, intervals.length - 1)] ?? 1000;
      await abortableDelay(Math.max(1, Math.min(wait, deadline - Date.now())));
    }
    const timeoutMessage = `Timeout ${timeout}ms exceeded while waiting on the predicate`;
    const message =
      lastError !== undefined
        ? `${lastError instanceof Error ? lastError.message : String(lastError)}\n\nCall Log:\n- ${timeoutMessage}`
        : timeoutMessage;
    handleSoftOrThrow(new Error(message), this.soft);
  }
}

class ValueAssertionsImpl extends BaseValueAssertions implements ValueAssertions {
  get not(): ValueAssertions {
    return makeValueAssertions(
      this.actual,
      !this.negate,
      this.soft,
      this.inPoll,
      this.customMatchers,
      this.configuredTimeout
    );
  }

  get resolves(): PromiseValueAssertions {
    return makePromiseAssertions(this.actual, 'resolves', this.negate, this.soft, this.customMatchers);
  }

  get rejects(): PromiseValueAssertions {
    return makePromiseAssertions(this.actual, 'rejects', this.negate, this.soft, this.customMatchers);
  }
}

class LocatorAssertionsImpl extends BaseValueAssertions implements LocatorAssertions {
  private readonly loc: LocatorImpl;
  private readonly defaultTimeout: number;

  constructor(
    loc: LocatorImpl,
    negate: boolean,
    soft: boolean,
    customMatchers: CustomMatchers,
    configuredTimeout?: number
  ) {
    super(loc, negate, soft, false, customMatchers);
    this.loc = loc;
    this.defaultTimeout = configuredTimeout ?? getActiveExpectContext()?.defaultExpectTimeout ?? 5000;
  }

  get not(): LocatorAssertions {
    return makeLocatorAssertions(this.loc, !this.negate, this.soft, this.customMatchers, this.defaultTimeout);
  }

  private async runAssert(assertion: unknown, timeout?: number): Promise<void> {
    if (!this.soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    const timeoutMs = timeout ?? this.defaultTimeout;
    try {
      await this.loc.client.send(this.loc.sessionId, 'assert_locator', {
        locator: this.loc.chain,
        assertion,
        negate: this.negate,
        timeout_ms: timeoutMs,
      });
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      if (isPlayRightRpcError(err) && !err.message.includes('Locator:')) {
        const orig = err.message;
        const pageUrl = this.loc.ownerPage?.url();
        const details = [`Locator: ${this.loc.toString()}`];
        if (pageUrl) details.push(`Page: ${pageUrl}`);
        details.push(`Timeout: ${timeoutMs}ms`);
        const enriched = `${orig}\n${details.join('\n')}`;
        err.message = enriched;
        if (typeof err.stack === 'string') {
          const idx = err.stack.indexOf(orig);
          if (idx >= 0) {
            err.stack = `${err.stack.slice(0, idx)}${enriched}${err.stack.slice(idx + orig.length)}`;
          }
        }
      }
      try {
        recordErrorMeta(err, this.loc._describe(), this.loc);
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
    }
  }

  /**
   * Retries `read` until `accept(value)` agrees with the assertion (or its negation) or the
   * timeout passes; a missing element counts as "not yet" (see below for `.not.`).
   */
  private async runPolled<T>(
    label: string,
    expectedDesc: string,
    read: () => Promise<T>,
    accept: (value: T) => boolean,
    timeout?: number
  ): Promise<void> {
    const ctx = getActiveExpectContext();
    if (!this.soft) clearTransientErrorMeta(ctx);
    const budget = timeout ?? this.defaultTimeout;
    const deadline = Date.now() + budget;
    let received = 'element not found';
    for (;;) {
      try {
        const value = await read();
        received = fmtValue(value);
        if (accept(value) !== this.negate) return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        const code = (err as { code?: string }).code;
        if (code !== 'ELEMENT_NOT_FOUND') {
          try {
            recordErrorMeta(err, this.loc._describe(), this.loc);
          } catch (recorded) {
            handleSoftOrThrow(recorded, this.soft);
            return;
          }
        }
        // As in Playwright: an element that is not there is not in the viewport, so
        // `.not.toBeInViewport()` holds. For every other assertion a locator that matches
        // nothing fails in both directions (a mistyped selector must not turn `.not.` green).
        if (code === 'ELEMENT_NOT_FOUND' && this.negate && label.startsWith('toBeInViewport')) {
          return;
        }
        received = 'element not found';
      }
      if (Date.now() >= deadline) break;
      await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
    }
    if (ctx) {
      ctx.lastFailedLocator = this.loc._describe();
      ctx.lastExpected = this.negate ? `not ${expectedDesc}` : expectedDesc;
      ctx.lastActual = received;
    }
    const locLine = this.loc.customDescription ? `\nLocator: ${this.loc.toString()}` : '';
    handleSoftOrThrow(
      new Error(
        `expect(locator).${this.negate ? 'not.' : ''}${label} failed after ${budget}ms${locLine}\n\nExpected: ${this.negate ? 'not ' : ''}${expectedDesc}\nReceived: ${received}`
      ),
      this.soft
    );
  }

  async toBeInViewport(opts?: { ratio?: number; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeInViewport', opts);
    const ratio = opts?.ratio;
    return this.runPolled<number>(
      'toBeInViewport()',
      ratio === undefined ? 'viewport ratio > 0' : `viewport ratio >= ${ratio}`,
      () => this.loc.evaluateImmediate<number>(VIEWPORT_RATIO_FN, undefined),
      (seen) => (ratio === undefined || ratio === 0 ? seen > 0 : seen >= ratio - 1e-9),
      opts?.timeout
    );
  }

  async toHaveCSS(name: string, value: string | RegExp, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveCSS', opts);
    return this.runPolled<string>(
      `toHaveCSS(${JSON.stringify(name)})`,
      fmtValue(value),
      () =>
        this.loc.evaluateImmediate<string, string>(
          '(el, prop) => getComputedStyle(el).getPropertyValue(prop)',
          name
        ),
      (seen) =>
        value instanceof RegExp
          ? new RegExp(value.source, value.flags.replace(/g/g, '')).test(seen)
          : seen === value,
      opts?.timeout
    );
  }

  async toBeVisible(opts?: { visible?: boolean; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeVisible', opts);
    const wantVisible = opts?.visible ?? true;
    return this.runAssert(
      { assert: wantVisible ? 'to_be_visible' : 'to_be_hidden' },
      opts?.timeout
    );
  }

  async toBeHidden(opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toBeHidden', opts);
    return this.runAssert({ assert: 'to_be_hidden' }, opts?.timeout);
  }

  async toBeEnabled(opts?: { enabled?: boolean; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeEnabled', opts);
    const wantEnabled = opts?.enabled ?? true;
    return this.runAssert(
      { assert: wantEnabled ? 'to_be_enabled' : 'to_be_disabled' },
      opts?.timeout
    );
  }

  async toBeDisabled(opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toBeDisabled', opts);
    return this.runAssert({ assert: 'to_be_disabled' }, opts?.timeout);
  }

  async toBeChecked(opts?: { checked?: boolean; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeChecked', opts);
    return this.runAssert(
      { assert: 'to_be_checked', checked: opts?.checked ?? true },
      opts?.timeout
    );
  }

  async toBeFocused(opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toBeFocused', opts);
    return this.runAssert({ assert: 'to_be_focused' }, opts?.timeout);
  }

  async toHaveText(
    expected: string | RegExp | Array<string | RegExp>,
    opts?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveText', opts);
    const matchAll = Array.isArray(expected);
    const arr = matchAll ? expected : [expected];
    const matchers: StringMatcherPayload[] = arr.map((x) => toStringMatcher(x, true));
    return this.runAssert(
      {
        assert: 'to_have_text',
        expected: matchers,
        use_inner_text: !!opts?.useInnerText,
        ignore_case: !!opts?.ignoreCase,
        match_all: matchAll,
      },
      opts?.timeout
    );
  }

  async toContainText(
    expected: string | RegExp | Array<string | RegExp>,
    opts?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toContainText', opts);
    const matchAll = Array.isArray(expected);
    const arr = matchAll ? expected : [expected];
    const matchers: StringMatcherPayload[] = arr.map((x) => toStringMatcher(x, false));
    return this.runAssert(
      {
        assert: 'to_contain_text',
        expected: matchers,
        use_inner_text: !!opts?.useInnerText,
        ignore_case: !!opts?.ignoreCase,
        match_all: matchAll,
      },
      opts?.timeout
    );
  }

  async toHaveValue(value: string | RegExp, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveValue', opts);
    return this.runAssert(
      { assert: 'to_have_value', expected: toStringMatcher(value, true) },
      opts?.timeout
    );
  }

  async toHaveAttribute(
    name: string,
    valueOrOpts?: string | RegExp | TimeoutOption,
    opts?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    let value: string | RegExp | undefined;
    let resolvedOpts: { ignoreCase?: boolean; timeout?: number } | undefined = opts;
    if (
      resolvedOpts === undefined &&
      valueOrOpts !== undefined &&
      typeof valueOrOpts === 'object' &&
      !(valueOrOpts instanceof RegExp)
    ) {
      resolvedOpts = valueOrOpts;
      value = undefined;
    } else {
      value = valueOrOpts as string | RegExp | undefined;
    }
    assertSupportedOptions('expect.toHaveAttribute', resolvedOpts);
    return this.runAssert(
      {
        assert: 'to_have_attribute',
        name,
        expected: value !== undefined ? toStringMatcher(value, true) : undefined,
        ignore_case: !!resolvedOpts?.ignoreCase,
      },
      resolvedOpts?.timeout
    );
  }

  async toHaveClass(
    expected: string | RegExp | Array<string | RegExp>,
    opts?: TimeoutOption
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveClass', opts);
    const matchAll = Array.isArray(expected);
    const arr = matchAll ? expected : [expected];
    const matchers: StringMatcherPayload[] = arr.map((x) => toStringMatcher(x, true));
    return this.runAssert(
      { assert: 'to_have_class', expected: matchers, match_all: matchAll },
      opts?.timeout
    );
  }

  async toContainClass(expected: string | string[], opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toContainClass', opts);
    if (Array.isArray(expected)) {
      const requiredLists = expected.map((e) => e.trim().split(/\s+/).filter(Boolean));
      return this.runPolled<string[]>(
        `toContainClass(${fmtValue(expected)})`,
        fmtValue(expected),
        () =>
          this.loc.evaluateAll<string[]>(
            '(els) => els.map((el) => typeof el.className === "string" ? el.className : (el.getAttribute("class") ?? ""))'
          ),
        (seen) =>
          seen.length === requiredLists.length &&
          requiredLists.every((req, i) => {
            const actual = new Set((seen[i] ?? '').trim().split(/\s+/).filter(Boolean));
            return req.every((cls) => actual.has(cls));
          }),
        opts?.timeout
      );
    }
    const required = expected.trim().split(/\s+/).filter(Boolean);
    return this.runPolled<string>(
      `toContainClass(${fmtValue(expected)})`,
      fmtValue(expected),
      () =>
        this.loc.evaluateImmediate<string>(
          '(el) => typeof el.className === "string" ? el.className : (el.getAttribute("class") ?? "")',
          undefined
        ),
      (seen) => {
        const actual = new Set(seen.trim().split(/\s+/).filter(Boolean));
        return required.every((cls) => actual.has(cls));
      },
      opts?.timeout
    );
  }

  async toHaveCount(count: number, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveCount', opts);
    return this.runAssert({ assert: 'to_have_count', count }, opts?.timeout);
  }

  async toBeEmpty(opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toBeEmpty', opts);
    return this.runAssert({ assert: 'to_be_empty' }, opts?.timeout);
  }

  async toBeAttached(opts?: { attached?: boolean; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeAttached', opts);
    return this.runAssert(
      { assert: 'to_be_attached', attached: opts?.attached ?? true },
      opts?.timeout
    );
  }

  async toBeEditable(opts?: { editable?: boolean; timeout?: number }): Promise<void> {
    assertSupportedOptions('expect.toBeEditable', opts);
    return this.runAssert(
      { assert: 'to_be_editable', editable: opts?.editable ?? true },
      opts?.timeout
    );
  }

  async toHaveId(id: string | RegExp, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveId', opts);
    return this.runAssert(
      { assert: 'to_have_id', expected: toStringMatcher(id, true) },
      opts?.timeout
    );
  }

  async toHaveValues(values: Array<string | RegExp>, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveValues', opts);
    return this.runAssert(
      { assert: 'to_have_values', expected: values.map((v) => toStringMatcher(v, true)) },
      opts?.timeout
    );
  }

  async toHaveAccessibleName(
    name: string | RegExp,
    opts?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveAccessibleName', opts);
    return this.runAssert(
      {
        assert: 'to_have_accessible_name',
        expected: toStringMatcher(name, true),
        ignore_case: !!opts?.ignoreCase,
      },
      opts?.timeout
    );
  }

  async toHaveAccessibleDescription(
    description: string | RegExp,
    opts?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveAccessibleDescription', opts);
    return this.runAssert(
      {
        assert: 'to_have_accessible_description',
        expected: toStringMatcher(description, true),
        ignore_case: !!opts?.ignoreCase,
      },
      opts?.timeout
    );
  }

  async toHaveAccessibleErrorMessage(
    errorMessage: string | RegExp,
    opts?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveAccessibleErrorMessage', opts);
    return this.runAssert(
      {
        assert: 'to_have_accessible_error_message',
        expected: toStringMatcher(errorMessage, true),
        ignore_case: !!opts?.ignoreCase,
      },
      opts?.timeout
    );
  }

  async toHaveRole(role: AriaRole, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveRole', opts);
    return this.runAssert({ assert: 'to_have_role', role }, opts?.timeout);
  }

  async toHaveJSProperty(name: string, value: unknown, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveJSProperty', opts);
    return this.runPolled<unknown>(
      `toHaveJSProperty(${JSON.stringify(name)})`,
      fmtValue(value),
      async () => {
        const res = await this.loc.evaluateImmediate<unknown, string>(
          `(el, prop) => {
            const v = el[prop];
            if (typeof v === 'number') {
              if (Number.isNaN(v)) return { __pr_num: 'NaN' };
              if (v === Infinity) return { __pr_num: 'Infinity' };
              if (v === -Infinity) return { __pr_num: '-Infinity' };
              if (Object.is(v, -0)) return { __pr_num: '-0' };
            }
            return v;
          }`,
          name
        );
        if (res && typeof res === 'object' && '__pr_num' in (res as Record<string, unknown>)) {
          const tag = (res as { __pr_num: string }).__pr_num;
          if (tag === 'NaN') return NaN;
          if (tag === 'Infinity') return Infinity;
          if (tag === '-Infinity') return -Infinity;
          if (tag === '-0') return -0;
        }
        return res;
      },
      (seen) => recursiveEquals(seen, value),
      opts?.timeout
    );
  }

  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
  toMatchAriaSnapshot(options?: AriaSnapshotOptions): Promise<void>;
  async toMatchAriaSnapshot(
    expectedOrOpts?: string | AriaSnapshotOptions,
    opts?: TimeoutOption
  ): Promise<void> {
    if (typeof expectedOrOpts === 'string') {
      assertSupportedOptions('expect.toMatchAriaSnapshot', opts);
    } else if (expectedOrOpts && typeof expectedOrOpts === 'object' && !Array.isArray(expectedOrOpts)) {
      assertSupportedOptions('expect.toMatchAriaSnapshot', expectedOrOpts);
    }
    const ctx = getActiveExpectContext();
    if (typeof expectedOrOpts === 'string') {
      let assertion: unknown;
      try {
        assertion = await ariaSnapshotAssertion(expectedOrOpts);
      } catch (err) {
        if (!this.soft) clearTransientErrorMeta(ctx);
        const detail = err instanceof Error ? err.message : String(err);
        const wrapped = new Error(
          `expect(locator).${this.negate ? 'not.' : ''}toMatchAriaSnapshot(expected) failed\n\nError: ${detail}`
        );
        try {
          recordErrorMeta(wrapped, this.loc._describe(), this.loc);
        } catch (recorded) {
          handleSoftOrThrow(recorded, this.soft);
        }
        return;
      }
      return this.runAssert(assertion, opts?.timeout);
    }

    if (
      expectedOrOpts !== undefined &&
      (typeof expectedOrOpts !== 'object' ||
        expectedOrOpts === null ||
        Array.isArray(expectedOrOpts))
    ) {
      if (!this.soft) clearTransientErrorMeta(ctx);
      const wrapped = new Error(
        `expect(locator).${this.negate ? 'not.' : ''}toMatchAriaSnapshot() failed\n\nError: expected argument must be a YAML template string or an options object { name?, timeout? }`
      );
      try {
        recordErrorMeta(wrapped, this.loc._describe(), this.loc);
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
      return;
    }

    if (this.negate) {
      if (!this.soft) clearTransientErrorMeta(ctx);
      handleSoftOrThrow(
        new Error(
          'expect(locator).not.toMatchAriaSnapshot() cannot be used with snapshot files (.aria.yml)'
        ),
        this.soft
      );
      return;
    }

    const fileOpts = expectedOrOpts as AriaSnapshotOptions | undefined;
    const timeout = fileOpts?.timeout ?? opts?.timeout ?? this.defaultTimeout;

    let snapshotPath: string;
    try {
      snapshotPath = resolveAriaSnapshotPath(fileOpts?.name, ctx);
    } catch (err) {
      if (!this.soft) clearTransientErrorMeta(ctx);
      const detail = err instanceof Error ? err.message : String(err);
      const wrapped = new Error(`expect(locator).toMatchAriaSnapshot() failed\n\nError: ${detail}`);
      try {
        recordErrorMeta(wrapped, this.loc._describe(), this.loc);
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
      return;
    }

    if (!this.soft) clearTransientErrorMeta(ctx);

    const writeActualSnapshot = async (): Promise<void> => {
      const actual = await this.loc.ariaSnapshot({ timeout });
      const normalized = actual.endsWith('\n') ? actual : `${actual}\n`;
      fs.mkdirSync(path.dirname(snapshotPath), { recursive: true });
      fs.writeFileSync(snapshotPath, normalized, 'utf8');
    };

    if (!fs.existsSync(snapshotPath)) {
      try {
        await writeActualSnapshot();
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        try {
          recordErrorMeta(err, this.loc._describe(), this.loc);
        } catch (recorded) {
          handleSoftOrThrow(recorded, this.soft);
        }
        return;
      }
      if (ctx?.updateSnapshots) {
        return;
      }
      handleSoftOrThrow(
        new Error(`A snapshot doesn't exist at ${snapshotPath}, writing actual.`),
        this.soft
      );
      return;
    }

    const fileContent = fs.readFileSync(snapshotPath, 'utf8');
    let assertion: unknown;
    try {
      const { parseAriaTemplate } = await loadAriaTemplate();
      const trimmed = fileContent.trimEnd();
      assertion = {
        assert: 'to_match_aria_snapshot',
        template: parseAriaTemplate(trimmed),
        expected: trimmed,
      };
    } catch (err) {
      if (ctx?.updateSnapshots) {
        try {
          await writeActualSnapshot();
        } catch (writeErr) {
          if (isTestAbortedError(writeErr)) throw writeErr;
          try {
            recordErrorMeta(writeErr, this.loc._describe(), this.loc);
          } catch (recorded) {
            handleSoftOrThrow(recorded, this.soft);
          }
        }
        return;
      }
      const detail = err instanceof Error ? err.message : String(err);
      const wrapped = new Error(
        `expect(locator).toMatchAriaSnapshot() failed\n\nSnapshot: ${snapshotPath}\nError: ${detail}`
      );
      try {
        recordErrorMeta(wrapped, this.loc._describe(), this.loc);
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
      return;
    }

    try {
      await this.loc.client.send(this.loc.sessionId, 'assert_locator', {
        locator: this.loc.chain,
        assertion,
        negate: false,
        timeout_ms: timeout,
      });
      return;
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      if (ctx?.updateSnapshots) {
        try {
          await writeActualSnapshot();
        } catch (writeErr) {
          if (isTestAbortedError(writeErr)) throw writeErr;
          try {
            recordErrorMeta(writeErr, this.loc._describe(), this.loc);
          } catch (recorded) {
            handleSoftOrThrow(recorded, this.soft);
          }
        }
        return;
      }
      if (err instanceof Error && !err.message.includes(snapshotPath)) {
        err.message = `${err.message}\n\nSnapshot: ${snapshotPath}`;
      }
      try {
        recordErrorMeta(err, this.loc._describe(), this.loc);
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
    }
  }

  async toMatchScreenshot(
    nameOrOpts?: string | VisualDiffOptions,
    opts?: VisualDiffOptions
  ): Promise<void> {
    const resolvedOpts = typeof nameOrOpts === 'string' ? opts : nameOrOpts;
    assertSupportedOptions('expect.toHaveScreenshot', resolvedOpts);
    return runMatchScreenshot(
      this.loc.client,
      this.loc.sessionId,
      this.loc,
      nameOrOpts,
      opts,
      this.negate,
      this.soft,
      this.defaultTimeout
    );
  }

  async toHaveScreenshot(
    nameOrOpts?: string | VisualDiffOptions,
    opts?: VisualDiffOptions
  ): Promise<void> {
    const resolvedOpts = typeof nameOrOpts === 'string' ? opts : nameOrOpts;
    assertSupportedOptions('expect.toHaveScreenshot', resolvedOpts);
    return runMatchScreenshot(
      this.loc.client,
      this.loc.sessionId,
      this.loc,
      nameOrOpts,
      opts,
      this.negate,
      this.soft,
      this.defaultTimeout
    );
  }

  async toPassAccessibilityAudit(opts?: AccessibilityAuditOptions): Promise<void> {
    if (!this.soft) clearTransientErrorMeta(getActiveExpectContext());
    try {
      const { formatAccessibilityFailure, runAccessibilityAudit } = await import('./audits/a11y.ts');
      const result = await runAccessibilityAudit(this.loc as unknown as Locator, opts);
      const passed = this.negate ? !result.passed : result.passed;
      if (!passed) {
        const maxV = opts?.maxViolations ?? 0;
        const msg = this.negate
          ? `expect(locator).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}`
          : formatAccessibilityFailure(result, maxV);
        handleSoftOrThrow(new Error(msg), this.soft);
      }
    } catch (err) {
      if (isTestAbortedError(err) || !this.soft) throw err;
      handleSoftOrThrow(err, true);
    }
  }
}

class PageAssertionsImpl extends BaseValueAssertions implements PageAssertions {
  private readonly page: PageImpl;
  private readonly defaultTimeout: number;

  constructor(
    page: PageImpl,
    negate: boolean,
    soft: boolean,
    customMatchers: CustomMatchers,
    configuredTimeout?: number
  ) {
    super(page, negate, soft, false, customMatchers);
    this.page = page;
    this.defaultTimeout = configuredTimeout ?? getActiveExpectContext()?.defaultExpectTimeout ?? 5000;
  }

  get not(): PageAssertions {
    return makePageAssertions(this.page, !this.negate, this.soft, this.customMatchers, this.defaultTimeout);
  }

  /** True when the assertion passed, along with whether the reply already stamped `page_url`. */
  private async runAssert(
    assertion: unknown,
    timeout?: number
  ): Promise<{ passed: boolean; hasPageUrl: boolean }> {
    if (!this.soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      const resp = await this.page.client.send(this.page.sessionId, 'assert_page', {
        assertion,
        negate: this.negate,
        timeout_ms: timeout ?? this.defaultTimeout,
      });
      return { passed: true, hasPageUrl: Boolean(resp.page_url) };
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      try {
        recordErrorMeta(err, 'page');
      } catch (recorded) {
        handleSoftOrThrow(recorded, this.soft);
      }
      return { passed: false, hasPageUrl: false };
    }
  }

  /**
   * Actions no longer wait for navigations the page starts later: once the URL assertion saw
   * one, `page.url()` reports it too, as in Playwright.
   */
  private async syncPageUrl(): Promise<void> {
    try {
      const resp = await this.page.client.send(this.page.sessionId, 'locator_query', {
        query: { query: 'page_url' },
      });
      if (resp.data?.payload) this.page.setKnownUrl(String(resp.data.payload));
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
    }
  }

  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
  toMatchAriaSnapshot(options?: AriaSnapshotOptions): Promise<void>;
  toMatchAriaSnapshot(
    expectedOrOpts?: string | AriaSnapshotOptions,
    opts?: TimeoutOption
  ): Promise<void> {
    return makeLocatorAssertions(
      this.page.locator('body') as unknown as LocatorImpl,
      this.negate,
      this.soft,
      this.customMatchers,
      this.defaultTimeout
    ).toMatchAriaSnapshot(expectedOrOpts as never, opts);
  }

  async toHaveURL(
    urlOrRegExp: string | RegExp | ((url: URL) => boolean),
    opts?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('expect.toHaveURL', opts);
    if (typeof urlOrRegExp === 'function') {
      const predicate = urlOrRegExp;
      if (!this.soft) clearTransientErrorMeta(getActiveExpectContext());
      const deadline = Date.now() + (opts?.timeout ?? this.defaultTimeout);
      let last = '';
      for (;;) {
        let ok = false;
        try {
          const resp = await this.page.client.send(this.page.sessionId, 'locator_query', {
            query: { query: 'page_url' },
          });
          last = String(resp.data?.payload ?? '');
          ok = !!predicate(new URL(last));
        } catch (err) {
          if (isTestAbortedError(err)) throw err;
          // Mid-navigation read or a URL the predicate rejects: try again.
          ok = false;
        }
        if (ok !== this.negate) {
          if (ok) this.page.setKnownUrl(last);
          return;
        }
        if (Date.now() >= deadline) break;
        await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
      }
      const ctx = getActiveExpectContext();
      if (ctx) {
        ctx.lastFailedLocator = 'page';
        ctx.lastExpected = `${this.negate ? 'not ' : ''}URL accepted by the predicate`;
        ctx.lastActual = last;
      }
      handleSoftOrThrow(
        new Error(
          `expect(page).${this.negate ? 'not.' : ''}toHaveURL(predicate) failed\nReceived: ${last}`
        ),
        this.soft
      );
      return;
    }
    const resolved =
      typeof urlOrRegExp === 'string' &&
      this.page.baseURL &&
      !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(urlOrRegExp)
        ? new URL(urlOrRegExp, this.page.baseURL).toString()
        : urlOrRegExp;
    let effective: string | RegExp = resolved;
    if (opts?.ignoreCase) {
      if (typeof resolved === 'string') {
        effective = new RegExp(`^${resolved.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`, 'i');
      } else if (!resolved.flags.includes('i')) {
        effective = new RegExp(resolved.source, `${resolved.flags}i`);
      }
    }
    const { passed, hasPageUrl } = await this.runAssert(
      { assert: 'to_have_url', expected: toStringMatcher(effective, true) },
      opts?.timeout
    );
    if (passed && !this.negate && !hasPageUrl) await this.syncPageUrl();
  }

  async toHaveTitle(titleOrRegExp: string | RegExp, opts?: TimeoutOption): Promise<void> {
    assertSupportedOptions('expect.toHaveTitle', opts);
    await this.runAssert(
      {
        assert: 'to_have_title',
        expected: toStringMatcher(titleOrRegExp, true),
      },
      opts?.timeout
    );
  }

  async toMatchScreenshot(
    nameOrOpts?: string | VisualDiffOptions,
    opts?: VisualDiffOptions
  ): Promise<void> {
    const resolvedOpts = typeof nameOrOpts === 'string' ? opts : nameOrOpts;
    assertSupportedOptions('expect.toHaveScreenshot', resolvedOpts);
    return runMatchScreenshot(
      this.page.client,
      this.page.sessionId,
      undefined,
      nameOrOpts,
      opts,
      this.negate,
      this.soft,
      this.defaultTimeout
    );
  }

  async toHaveScreenshot(
    nameOrOpts?: string | VisualDiffOptions,
    opts?: VisualDiffOptions
  ): Promise<void> {
    const resolvedOpts = typeof nameOrOpts === 'string' ? opts : nameOrOpts;
    assertSupportedOptions('expect.toHaveScreenshot', resolvedOpts);
    return runMatchScreenshot(
      this.page.client,
      this.page.sessionId,
      undefined,
      nameOrOpts,
      opts,
      this.negate,
      this.soft,
      this.defaultTimeout
    );
  }

  async toPassAccessibilityAudit(opts?: AccessibilityAuditOptions): Promise<void> {
    if (!this.soft) clearTransientErrorMeta(getActiveExpectContext());
    try {
      const { formatAccessibilityFailure, runAccessibilityAudit } = await import('./audits/a11y.ts');
      const result = await runAccessibilityAudit(this.page as unknown as Page, opts);
      const passed = this.negate ? !result.passed : result.passed;
      if (!passed) {
        const maxV = opts?.maxViolations ?? 0;
        const msg = this.negate
          ? `expect(page).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}`
          : formatAccessibilityFailure(result, maxV);
        handleSoftOrThrow(new Error(msg), this.soft);
      }
    } catch (err) {
      if (isTestAbortedError(err) || !this.soft) throw err;
      handleSoftOrThrow(err, true);
    }
  }

  async toMeetPerformanceBudget(budget: PerformanceBudget): Promise<void> {
    if (!this.soft) clearTransientErrorMeta(getActiveExpectContext());
    try {
      const { formatPerformanceFailure, runPerformanceBudget } = await import('./audits/perf.ts');
      const result = await runPerformanceBudget(this.page as unknown as Page, budget);
      const passed = this.negate ? !result.passed : result.passed;
      if (!passed) {
        const msg = this.negate
          ? `expect(page).not.toMeetPerformanceBudget() failed: all metrics stayed within budget on ${result.metrics.url}`
          : formatPerformanceFailure(result);
        handleSoftOrThrow(new Error(msg), this.soft);
      }
    } catch (err) {
      if (isTestAbortedError(err) || !this.soft) throw err;
      handleSoftOrThrow(err, true);
    }
  }

  async toPassSecurityAudit(opts?: SecurityAuditOptions): Promise<void> {
    if (!this.soft) clearTransientErrorMeta(getActiveExpectContext());
    try {
      const { formatSecurityFailure, runSecurityAudit } = await import('./audits/security.ts');
      const result = await runSecurityAudit(this.page as unknown as Page, opts);
      const passed = this.negate ? !result.passed : result.passed;
      if (!passed) {
        const sev = opts?.failOnSeverity ?? 'high';
        const msg = this.negate
          ? `expect(page).not.toPassSecurityAudit() failed: expected security findings at severity >= ${sev}, but found 0 on ${result.url}`
          : formatSecurityFailure(result, sev);
        handleSoftOrThrow(new Error(msg), this.soft);
      }
    } catch (err) {
      if (isTestAbortedError(err) || !this.soft) throw err;
      handleSoftOrThrow(err, true);
    }
  }
}

/**
 * Reads `stylePath` (`string | string[]`) resolved relative to `process.cwd()`, verifying every
 * entry is a regular non-symlink file and enforcing a <= 1 MiB combined CSS cap before RPC.
 */
function resolveStylePathCss(stylePath: string | string[]): string {
  const entries = Array.isArray(stylePath) ? stylePath : [stylePath];
  if (entries.length === 0) return '';
  const chunks: string[] = [];
  let totalBytes = 0;
  const openFlags =
    fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0) | (fs.constants.O_NONBLOCK ?? 0);
  for (let idx = 0; idx < entries.length; idx++) {
    const raw = entries[idx];
    if (typeof raw !== 'string' || raw.length === 0 || raw.includes('\0')) {
      throw new Error('expect.toHaveScreenshot: stylePath must be a non-empty file path string');
    }
    const resolved = path.resolve(process.cwd(), raw);
    let lst: fs.Stats;
    try {
      lst = fs.lstatSync(resolved);
    } catch (err) {
      throw new Error(
        `expect.toHaveScreenshot: failed to stat stylePath "${raw}": ${err instanceof Error ? err.message : String(err)}`
      );
    }
    if (!lst.isFile()) {
      throw new Error(
        `expect.toHaveScreenshot: stylePath "${raw}" must be a regular file`
      );
    }
    const sepBytes = idx > 0 ? 1 : 0;
    if (lst.size + sepBytes > MAX_SCREENSHOT_STYLE_BYTES - totalBytes) {
      throw new Error(
        `expect.toHaveScreenshot: stylePath CSS exceeds maximum total size of ${MAX_SCREENSHOT_STYLE_BYTES} bytes`
      );
    }
    let fd: number;
    try {
      fd = fs.openSync(resolved, openFlags);
    } catch (err) {
      throw new Error(
        `expect.toHaveScreenshot: failed to open stylePath "${raw}": ${err instanceof Error ? err.message : String(err)}`
      );
    }
    try {
      const fst = fs.fstatSync(fd);
      if (!fst.isFile()) {
        throw new Error(
          `expect.toHaveScreenshot: stylePath "${raw}" must be a regular file`
        );
      }
      const remaining = MAX_SCREENSHOT_STYLE_BYTES - totalBytes - sepBytes;
      if (fst.size > remaining) {
        throw new Error(
          `expect.toHaveScreenshot: stylePath CSS exceeds maximum total size of ${MAX_SCREENSHOT_STYLE_BYTES} bytes`
        );
      }
      const buf = Buffer.allocUnsafe(remaining + 1);
      let offset = 0;
      while (offset <= remaining) {
        const n = fs.readSync(fd, buf, offset, buf.length - offset, null);
        if (n <= 0) break;
        offset += n;
      }
      if (offset > remaining) {
        throw new Error(
          `expect.toHaveScreenshot: stylePath CSS exceeds maximum total size of ${MAX_SCREENSHOT_STYLE_BYTES} bytes`
        );
      }
      totalBytes += sepBytes + offset;
      chunks.push(buf.subarray(0, offset).toString('utf8'));
    } finally {
      fs.closeSync(fd);
    }
  }
  return chunks.join('\n');
}

function isMissingBaselineError(err: { message: string }): boolean {
  return (
    err.message.includes("A snapshot doesn't exist at") ||
    err.message.includes('no snapshot exists at')
  );
}

function isRetryableScreenshotError(err: unknown): boolean {
  if (!isPlayRightRpcError(err)) return false;
  if (
    err.code !== 'VISUAL_DIFF_FAILED' &&
    err.code !== 'ELEMENT_NOT_FOUND' &&
    err.code !== 'ELEMENT_NOT_VISIBLE'
  ) {
    return false;
  }
  // Never retry a first-run missing baseline that was just written (otherwise the retry would
  // compare against the freshly written file and falsely pass).
  if (isMissingBaselineError(err)) {
    return false;
  }
  return true;
}

async function runMatchScreenshot(
  client: PageImpl['client'],
  sessionId: string,
  locator: LocatorImpl | undefined,
  nameOrOpts?: string | VisualDiffOptions,
  maybeOpts?: VisualDiffOptions,
  negate = false,
  soft = false,
  defaultTimeout = 5000
): Promise<void> {
  const ctx = getActiveExpectContext();
  if (!soft) {
    clearTransientErrorMeta(ctx);
  }
  let rawName: string;
  let opts: VisualDiffOptions | undefined;
  if (typeof nameOrOpts === 'string') {
    rawName = nameOrOpts;
    opts = maybeOpts;
  } else {
    opts = nameOrOpts ?? maybeOpts;
    const seq = ctx ? (ctx.screenshotSeq = (ctx.screenshotSeq ?? 0) + 1) : 1;
    const baseTitle = ctx?.testInfo.titlePath.join('-') || 'snapshot';
    rawName = `${baseTitle}-${seq}`;
  }

  if (opts?.clip !== undefined) {
    const { x, y, width, height } = opts.clip;
    if (
      !Number.isFinite(x) ||
      !Number.isFinite(y) ||
      !Number.isFinite(width) ||
      !Number.isFinite(height) ||
      width <= 0 ||
      height <= 0
    ) {
      handleSoftOrThrow(
        new Error('Clipped area is either empty or outside the resulting image'),
        soft
      );
      return;
    }
  }

  let resolvedStyle: string | undefined;
  if (opts?.stylePath !== undefined) {
    try {
      const css = resolveStylePathCss(opts.stylePath);
      if (css.length > 0) resolvedStyle = css;
    } catch (err) {
      handleSoftOrThrow(err, soft);
      return;
    }
  }

  const specFile = ctx?.testInfo.file ?? 'default.spec.ts';
  const specDir = path.dirname(specFile);
  const specBase = path.basename(specFile);
  const engine = ctx?.engine ?? 'chromium';
  const snapshotDir = ctx?.snapshotDir ?? '__screenshots__';
  const safeName = rawName
    .replace(/\.(png|webp)$/i, '')
    .replace(/[^a-zA-Z0-9._-]+/g, '-');
  const omitBackground = !!opts?.omitBackground;
  let baselinePath: string;
  let playwrightBaselinePath: string | undefined;
  if (ctx?.hasSnapshotPathTemplate && typeof ctx.testInfo.snapshotPath === 'function') {
    const nameWithExt = /\.[a-zA-Z0-9]+$/.test(rawName) ? rawName : `${rawName}.png`;
    baselinePath = ctx.testInfo.snapshotPath(nameWithExt);
  } else {
    const ext = omitBackground ? 'png' : 'webp';
    baselinePath = path.join(
      specDir,
      snapshotDir,
      specBase,
      `${engine}-${safeName}.${ext}`
    );
    // Playwright's default baseline for a named screenshot, kept by a migrated suite:
    // `<spec>-snapshots/<name>-<project>-<platform>.png` (read only, until PlayRight has its own).
    if (typeof nameOrOpts === 'string' && /\.png$/i.test(rawName)) {
      const arg = rawName.replace(/\.png$/i, '').split('/').map(sanitizeForFilePath).join(path.sep);
      const project = ctx?.testInfo.project?.name ? `-${sanitizeForFilePath(ctx.testInfo.project.name)}` : '';
      playwrightBaselinePath = path.join(specDir, `${specBase}-snapshots`, `${arg}${project}-${process.platform}.png`);
    }
  }
  const artifactDir =
    ctx?.testInfo.outputDir ?? path.join(process.cwd(), 'test-results', safeName);
  const maskChains = (opts?.mask ?? [])
    .filter((m): m is LocatorImpl => isLocatorLike(m))
    .map((m) => m.chain);

  const timeout = Math.max(0, opts?.timeout ?? defaultTimeout);
  const deadline = Date.now() + timeout;
  const intervals = [50, 100, 100, 200, 250];
  let attempt = 0;

  const sendMatchScreenshot = (saveArtifacts: boolean) =>
    client.send(sessionId, 'match_screenshot', {
      locator: locator?.chain,
      baseline_path: baselinePath,
      playwright_baseline_path: playwrightBaselinePath,
      artifact_dir: artifactDir,
      update_snapshots: !!ctx?.updateSnapshots,
      threshold: opts?.threshold ?? ctx?.defaultVisualOpts?.threshold ?? 0.1,
      max_diff_pixels:
        opts?.maxDiffPixels ?? ctx?.defaultVisualOpts?.maxDiffPixels,
      max_diff_pixel_ratio:
        opts?.maxDiffPixelRatio ?? ctx?.defaultVisualOpts?.maxDiffPixelRatio,
      mask: maskChains,
      disable_animations: opts?.animations !== 'allow',
      full_page: !!opts?.fullPage,
      negate,
      ...(opts?.clip !== undefined
        ? {
            clip: {
              x: opts.clip.x,
              y: opts.clip.y,
              width: opts.clip.width,
              height: opts.clip.height,
            },
          }
        : {}),
      ...(resolvedStyle !== undefined ? { style: resolvedStyle } : {}),
      omit_background: omitBackground,
      ...(opts?.maskColor !== undefined ? { mask_color: opts.maskColor } : {}),
      ...(opts?.caret !== undefined ? { caret: opts.caret } : {}),
      ...(opts?.scale !== undefined ? { scale: opts.scale } : {}),
      save_artifacts: saveArtifacts,
    });

  while (true) {
    const saveArtifacts = timeout <= 0;
    try {
      await sendMatchScreenshot(saveArtifacts);
      if (!soft) {
        clearTransientErrorMeta(ctx);
      }
      return;
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      const now = Date.now();
      if (now < deadline && isRetryableScreenshotError(err)) {
        const delayMs = Math.min(
          intervals[Math.min(attempt, intervals.length - 1)],
          Math.max(1, deadline - now)
        );
        attempt++;
        await abortableDelay(delayMs);
        continue;
      }
      let finalErr: unknown = err;
      if (
        !saveArtifacts &&
        !negate &&
        isPlayRightRpcError(err) &&
        err.code === 'VISUAL_DIFF_FAILED' &&
        !isMissingBaselineError(err)
      ) {
        try {
          await sendMatchScreenshot(true);
          if (!soft) {
            clearTransientErrorMeta(ctx);
          }
          return;
        } catch (artifactErr) {
          if (isTestAbortedError(artifactErr)) throw artifactErr;
          finalErr = artifactErr;
        }
      }
      try {
        recordErrorMeta(
          finalErr,
          locator ? locator._describe() : 'page.toMatchScreenshot',
          locator
        );
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
      return;
    }
  }
}

const HTTP_STATUS_TEXT: Record<number, string | undefined> = STATUS_CODES;

/**
 * Ported from Playwright 1.65 `packages/isomorphic/mimeType.ts` `isTextualMimeType`
 * (Copyright Microsoft Corporation, Apache License 2.0).
 */
function isTextualMimeType(mimeType: string): boolean {
  return /^(text\/.*?|application\/(json|(x-)?javascript|xml.*?|ecmascript|graphql|x-www-form-urlencoded)|image\/svg(\+xml)?|application\/.*?(\+json|\+xml))(;\s*charset=.*)?$/.test(
    mimeType
  );
}

export interface MatcherReturnType {
  message: () => string;
  pass: boolean;
  name?: string;
  expected?: unknown;
  actual?: unknown;
  log?: string[];
}

export interface ExpectMatcherUtils {
  matcherHint(
    matcherName: string,
    received?: string,
    expected?: string,
    options?: {
      isNot?: boolean;
      promise?: string;
      secondArgument?: string;
      comment?: string;
    }
  ): string;
  printReceived(object: unknown): string;
  printExpected(value: unknown): string;
  stringify(object: unknown): string;
  printDiffOrStringify(
    expected: unknown,
    received: unknown,
    expectedLabel?: string,
    receivedLabel?: string
  ): string;
  diff(a: unknown, b: unknown): string | null;
  pluralize(word: string, count: number): string;
  EXPECTED_COLOR: (str: string) => string;
  RECEIVED_COLOR: (str: string) => string;
  DIM_COLOR: (str: string) => string;
  INVERTED_COLOR: (str: string) => string;
  BOLD_WEIGHT: (str: string) => string;
}

export interface ExpectMatcherState {
  isNot: boolean;
  promise: string;
  timeout: number;
  expand?: boolean;
  equals: (a: unknown, b: unknown, customTesters?: unknown[], strictCheck?: boolean) => boolean;
  utils: ExpectMatcherUtils;
}

/* eslint-disable @typescript-eslint/no-explicit-any */
export type CustomMatcher = (
  this: ExpectMatcherState,
  received: any,
  ...args: any[]
) => MatcherReturnType | Promise<MatcherReturnType>;

export type CustomMatchers = Record<string, CustomMatcher>;

export type BoundCustomMatchers<M extends CustomMatchers> = {
  [K in keyof M]: M[K] extends (this: any, received: any, ...args: infer Args) => infer R
    ? R extends PromiseLike<unknown>
      ? (...args: Args) => Promise<void>
      : (...args: Args) => void
    : never;
};

export type PollBoundCustomMatchers<M extends CustomMatchers> = {
  [K in keyof M]: M[K] extends (this: any, received: any, ...args: infer Args) => unknown
    ? (...args: Args) => Promise<void>
    : never;
};

export type ExtendedAssertions<Base, M extends CustomMatchers> = Omit<Base, 'not' | keyof M> &
  BoundCustomMatchers<M> & {
    readonly not: ExtendedAssertions<Base, M>;
  };

export type ExtendedPollAssertions<M extends CustomMatchers> = Omit<PollValueAssertions, 'not' | keyof M> &
  PollBoundCustomMatchers<M> & {
    readonly not: ExtendedPollAssertions<M>;
  };

export type ExpectMatchersOf<E> = E extends ExpectFn<infer M> ? M : Record<never, never>;

export type MergeExpectMatchers<T extends readonly ExpectFn<any>[]> =
  T extends readonly [infer Head, ...infer Tail extends readonly ExpectFn<any>[]]
    ? Omit<ExpectMatchersOf<Head>, keyof MergeExpectMatchers<Tail>> & MergeExpectMatchers<Tail>
    : Record<never, never>;
/* eslint-enable @typescript-eslint/no-explicit-any */

export interface ExpectFn<M extends CustomMatchers = Record<never, never>> {
  (actual: Locator, message?: ExpectMessage): ExtendedAssertions<LocatorAssertions, M>;
  (actual: Page, message?: ExpectMessage): ExtendedAssertions<PageAssertions, M>;
  (actual: unknown, message?: ExpectMessage): ExtendedAssertions<ValueAssertions, M>;
  soft: {
    (actual: Locator, message?: ExpectMessage): ExtendedAssertions<LocatorAssertions, M>;
    (actual: Page, message?: ExpectMessage): ExtendedAssertions<PageAssertions, M>;
    (actual: unknown, message?: ExpectMessage): ExtendedAssertions<ValueAssertions, M>;
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => ExtendedPollAssertions<M>;
  };
  poll: <T>(
    fn: () => T | Promise<T>,
    options?: { timeout?: number; intervals?: number[]; message?: string }
  ) => ExtendedPollAssertions<M>;
  configure(options: { timeout?: number; soft?: boolean; message?: string }): ExpectFn<M>;
  extend<Added extends CustomMatchers>(
    matchers: Added & ThisType<ExpectMatcherState>
  ): ExpectFn<Omit<M, keyof Added> & Added>;
  // Asymmetric matchers, usable in `toEqual`, `toStrictEqual`, `toMatchObject`, `toContainEqual`
  // (at any depth) or as the whole expected value. Typed `any` to fit any expected shape.
  /* eslint-disable @typescript-eslint/no-explicit-any */
  /** Matches any value created by `constructor` (primitives too: `expect.any(Number)`). */
  any(constructor: unknown): any;
  /** Matches anything but `null` and `undefined`. */
  anything(): any;
  /** An object with (at least) these properties, compared with `toEqual`. */
  objectContaining(expected: Record<string, unknown>): any;
  /** An array holding every item of `expected`, in any order. */
  arrayContaining(expected: unknown[]): any;
  stringContaining(expected: string): any;
  stringMatching(expected: string | RegExp): any;
  /** A number within `10 ** -numDigits / 2` of `expected` (`numDigits` defaults to 2). */
  closeTo(expected: number, numDigits?: number): any;
  not: {
    objectContaining(expected: Record<string, unknown>): any;
    arrayContaining(expected: unknown[]): any;
    stringContaining(expected: string): any;
    stringMatching(expected: string | RegExp): any;
    closeTo(expected: number, numDigits?: number): any;
  };
  /* eslint-enable @typescript-eslint/no-explicit-any */
}

/** Custom failure message, as `expect(value, 'message')` or `expect(value, { message })`. */
export type ExpectMessage = string | { message?: string };

function makePollAssertions<T>(
  fn: () => T | Promise<T>,
  negate: boolean,
  options?: { timeout?: number; intervals?: number[]; message?: string },
  soft = false,
  customMatchers: CustomMatchers = {}
): PollValueAssertions {
  const assertions = new PollValueAssertionsImpl(fn, negate, options, soft, customMatchers);
  const keys = Object.keys(customMatchers);
  if (keys.length > 0) {
    const out = assertions as unknown as Record<string, unknown>;
    for (const name of keys) {
      if (name === 'not' || typeof customMatchers[name] !== 'function') continue;
      out[name] = (...args: unknown[]) =>
        assertions.pollRun((v) => (v[name] as (...a: unknown[]) => unknown).apply(v, args));
    }
  }
  return assertions;
}

class PollValueAssertionsImpl<T> implements PollValueAssertions {
  private readonly fn: () => T | Promise<T>;
  private readonly negate: boolean;
  private readonly options?: { timeout?: number; intervals?: number[]; message?: string };
  private readonly soft: boolean;
  private readonly customMatchers: CustomMatchers;

  constructor(
    fn: () => T | Promise<T>,
    negate: boolean,
    options: { timeout?: number; intervals?: number[]; message?: string } | undefined,
    soft: boolean,
    customMatchers: CustomMatchers
  ) {
    this.fn = fn;
    this.negate = negate;
    this.options = options;
    this.soft = soft;
    this.customMatchers = customMatchers;
  }

  get not(): PollValueAssertions {
    return makePollAssertions(this.fn, !this.negate, this.options, this.soft, this.customMatchers);
  }

  async pollRun(op: (v: Record<string, unknown>) => unknown): Promise<void> {
    const ctx = getActiveExpectContext();
    if (!this.soft) {
      clearTransientErrorMeta(ctx);
    }
    const timeout = this.options?.timeout ?? ctx?.defaultExpectTimeout ?? 5000;
    const intervals = this.options?.intervals ?? [50, 100, 150];
    const deadline = Date.now() + timeout;
    let attempt = 0;
    let lastErr: unknown;
    let lastVal: unknown;
    let fnDidIpc = false;
    while (true) {
      const openPages = pageUrlListenerCount();
      // Always refresh on attempt 0 when any page is open (prevents stale `.not` false-passes),
      // and on later iterations whenever multiple pages/popups are open OR `fn()` did not issue
      // its own IPC on the previous iteration. Skip completely when 0 pages are open.
      if (openPages > 0 && (attempt === 0 || openPages > 1 || !fnDidIpc)) {
        await refreshPageUrls();
      }
      // Snapshot the IPC counter AFTER our own `refreshPageUrls()` ping so only IPCs made by
      // `fn()` itself mark `fnDidIpc = true`.
      const ipcBefore = getPageUrlIpcCount();
      try {
        const val = await this.fn();
        lastVal = val;
        const assertions = makeValueAssertions(val, this.negate, false, true, this.customMatchers);
        await op(assertions as unknown as Record<string, unknown>);
        return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        fnDidIpc = getPageUrlIpcCount() > ipcBefore;
        lastErr = err;
      }
      if (Date.now() >= deadline) {
        if (ctx && !this.soft) {
          try {
            ctx.lastActual = JSON.stringify(lastVal);
          } catch {
            ctx.lastActual = String(lastVal);
          }
        }
        const terminalErr = this.options?.message
          ? new Error(
              `${this.options.message}: ${lastErr instanceof Error ? lastErr.message : String(lastErr)}`
            )
          : lastErr;
        if (this.soft) {
          handleSoftOrThrow(terminalErr, true);
          return;
        }
        throw terminalErr;
      }
      const waitMs = intervals[Math.min(attempt++, intervals.length - 1)] ?? 100;
      await abortableDelay(Math.min(waitMs, Math.max(1, deadline - Date.now())));
    }
  }

  toBe(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBe(expected));
  }
  toEqual(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toEqual(expected));
  }
  toStrictEqual(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toStrictEqual(expected));
  }
  toContain(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toContain(expected));
  }
  toMatch(expected: string | RegExp): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toMatch(expected));
  }
  toBeTruthy(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeTruthy());
  }
  toBeFalsy(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeFalsy());
  }
  toBeNull(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeNull());
  }
  toBeUndefined(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeUndefined());
  }
  toBeDefined(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeDefined());
  }
  toBeNaN(): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeNaN());
  }
  toBeInstanceOf(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeInstanceOf(expected));
  }
  toBeGreaterThan(n: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeGreaterThan(n));
  }
  toBeGreaterThanOrEqual(n: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeGreaterThanOrEqual(n));
  }
  toBeLessThan(n: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeLessThan(n));
  }
  toBeLessThanOrEqual(n: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeLessThanOrEqual(n));
  }
  toBeCloseTo(expected: number, numDigits?: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toBeCloseTo(expected, numDigits));
  }
  toHaveLength(len: number): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toHaveLength(len));
  }
  toHaveProperty(keyPath: string | Array<string | number>, value?: unknown): Promise<void> {
    const hasVal = arguments.length > 1;
    return this.pollRun((v) =>
      hasVal
        ? (v as unknown as ValueAssertions).toHaveProperty(keyPath, value)
        : (v as unknown as ValueAssertions).toHaveProperty(keyPath)
    );
  }
  toMatchObject(expected: Record<string, unknown> | unknown[]): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toMatchObject(expected));
  }
  toContainEqual(expected: unknown): Promise<void> {
    return this.pollRun((v) => (v as unknown as ValueAssertions).toContainEqual(expected));
  }
}

const CUSTOM_MATCHERS = Symbol.for('playright.customMatchers');

const identityColor = (str: string) => str;

const SHARED_MATCHER_UTILS: ExpectMatcherUtils = {
  matcherHint(
    matcherName: string,
    received = 'received',
    expected = 'expected',
    options?: {
      isNot?: boolean;
      promise?: string;
      secondArgument?: string;
      comment?: string;
    }
  ): string {
    const clean = matcherName.startsWith('.') ? matcherName.slice(1) : matcherName;
    let hint = `expect(${received})`;
    if (options?.promise) hint += `.${options.promise}`;
    if (options?.isNot) hint += '.not';
    hint += `.${clean}(`;
    if (expected) {
      hint += expected;
      if (options?.secondArgument) hint += `, ${options.secondArgument}`;
    }
    hint += ')';
    if (options?.comment) hint += ` // ${options.comment}`;
    return hint;
  },
  printReceived: (object: unknown) => fmtValue(object),
  printExpected: (value: unknown) => fmtValue(value),
  stringify: (object: unknown) => fmtValue(object),
  printDiffOrStringify: (
    expected: unknown,
    received: unknown,
    expectedLabel = 'Expected',
    receivedLabel = 'Received'
  ) => `${expectedLabel}: ${fmtValue(expected)}\n${receivedLabel}: ${fmtValue(received)}`,
  diff: (a: unknown, b: unknown) => `Expected: ${fmtValue(a)}\nReceived: ${fmtValue(b)}`,
  pluralize: (word: string, count: number) => `${count} ${word}${count === 1 ? '' : 's'}`,
  EXPECTED_COLOR: identityColor,
  RECEIVED_COLOR: identityColor,
  DIM_COLOR: identityColor,
  INVERTED_COLOR: identityColor,
  BOLD_WEIGHT: identityColor,
};

function makeMatcherState(negate: boolean): ExpectMatcherState {
  return {
    isNot: negate,
    promise: '',
    timeout: getActiveExpectContext()?.defaultExpectTimeout ?? 5000,
    expand: true,
    equals: (a: unknown, b: unknown, _customTesters?: unknown[], strictCheck?: boolean) =>
      recursiveEquals(a, b, new Map(), !!strictCheck),
    utils: SHARED_MATCHER_UTILS,
  };
}

function handleCustomMatcherResult(
  result: MatcherReturnType,
  negate: boolean,
  soft: boolean,
  inPoll: boolean
): void {
  const passed = negate ? !result.pass : result.pass;
  if (passed) return;
  const ctx = getActiveExpectContext();
  if (ctx && !inPoll) {
    if (result.expected !== undefined) ctx.lastExpected = fmtValue(result.expected);
    if (result.actual !== undefined) ctx.lastActual = fmtValue(result.actual);
  }
  const msg =
    typeof result.message === 'function'
      ? result.message()
      : String(result.message ?? 'Custom matcher failed');
  handleSoftOrThrow(new Error(msg), soft);
}

function attachCustomMatchers<T extends object>(
  target: T,
  actual: unknown,
  negate: boolean,
  soft: boolean,
  inPoll: boolean,
  customMatchers: CustomMatchers
): T {
  const keys = Object.keys(customMatchers);
  if (keys.length === 0) return target;
  const out = target as Record<string, unknown>;
  for (const name of keys) {
    if (name === 'not') continue;
    const matcher = customMatchers[name];
    if (typeof matcher !== 'function') continue;
    out[name] = (...args: unknown[]) => {
      if (!soft && !inPoll) {
        clearTransientErrorMeta(getActiveExpectContext());
      }
      const state = makeMatcherState(negate);
      try {
        const raw = matcher.call(state, actual, ...args);
        if (
          raw &&
          (typeof raw === 'object' || typeof raw === 'function') &&
          typeof (raw as PromiseLike<MatcherReturnType>).then === 'function'
        ) {
          return Promise.resolve(raw)
            .then((resolved) => {
              handleCustomMatcherResult(resolved, negate, soft, inPoll);
            })
            .catch((err) => {
              handleSoftOrThrow(err, soft);
            });
        }
        handleCustomMatcherResult(raw as MatcherReturnType, negate, soft, inPoll);
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    };
  }
  return target;
}

/**
 * Tracks every async matcher reachable from `target` as `${name}.${matcher}`, so a test
 * timeout names the assertion it interrupted (`expect.toBeVisible`, `expect.not.toHaveText`).
 */
function trackAssertions<T extends object>(target: T, name: string, locator?: LocatorImpl): T {
  if (!hasActiveApiCallTracking()) return target;
  const describe = locator ? () => locator._describe() : undefined;
  return new Proxy(target, {
    get(t, prop) {
      const value = Reflect.get(t, prop, t);
      if (typeof prop !== 'string') return value;
      if (typeof value === 'function') {
        return (...args: unknown[]) =>
          trackApiCall(`${name}.${prop}`, describe, () =>
            (value as (...a: unknown[]) => unknown).apply(t, args)
          );
      }
      if (value && typeof value === 'object') return trackAssertions(value as object, `${name}.${prop}`, locator);
      return value;
    },
  });
}

/** Prefixes failures of every assertion reachable from `target` with the caller's message. */
function withMessage<T extends object>(target: T, message: unknown): T {
  const text =
    typeof message === 'string' ? message : (message as { message?: string } | undefined)?.message;
  if (!text) return target;
  const decorate = (err: unknown) => {
    // The abort error is one shared object reported as the test's timeout: leave it alone.
    if (err instanceof Error && !isTestAbortedError(err) && !err.message.startsWith(text)) {
      const prevMsg = err.message;
      err.message = `${text}\n\n${prevMsg}`;
      if (typeof err.stack === 'string' && !err.stack.includes(text)) {
        const header = `${err.name}: ${prevMsg}`;
        err.stack = err.stack.startsWith(header)
          ? `${err.name}: ${err.message}${err.stack.slice(header.length)}`
          : `${err.name}: ${err.message}\n${err.stack}`;
      }
    }
    return err;
  };
  return new Proxy(target, {
    get(t, prop) {
      const value = Reflect.get(t, prop, t);
      if (typeof value === 'function') {
        return (...args: unknown[]) => {
          // Soft failures are recorded, not thrown: they pick the message up from here.
          const softBefore = getActiveExpectContext()?.softErrors?.length ?? 0;
          const tagSoft = () => {
            const list = getActiveExpectContext()?.softErrors ?? [];
            for (let i = softBefore; i < list.length; i++) decorate(list[i]);
          };
          try {
            const out = (value as (...a: unknown[]) => unknown).apply(t, args);
            if (out && typeof (out as Promise<unknown>).then === 'function') {
              return (out as Promise<unknown>).then(
                (v) => {
                  tagSoft();
                  return v;
                },
                (e) => {
                  throw decorate(e);
                }
              );
            }
            tagSoft();
            return out;
          } catch (e) {
            throw decorate(e);
          }
        };
      }
      if (value && typeof value === 'object') return withMessage(value as object, text);
      return value;
    },
  });
}

interface ExpectConfig {
  timeout?: number;
  soft?: boolean;
  message?: string;
}

function expectImpl(
  actual: unknown,
  soft = false,
  message?: unknown,
  customMatchers: CustomMatchers = {},
  cfg?: ExpectConfig
): LocatorAssertions | PageAssertions | ValueAssertions {
  const effectiveSoft = soft || !!cfg?.soft;
  const effectiveMessage = message ?? cfg?.message;
  if (isLocatorLike(actual)) {
    return withMessage(
      trackAssertions(
        makeLocatorAssertions(actual, false, effectiveSoft, customMatchers, cfg?.timeout),
        'expect',
        actual
      ),
      effectiveMessage
    );
  }
  if (isPageBrand(actual)) {
    return withMessage(
      trackAssertions(
        makePageAssertions(actual as PageImpl, false, effectiveSoft, customMatchers, cfg?.timeout),
        'expect'
      ),
      effectiveMessage
    );
  }
  return withMessage(
    trackAssertions(
      makeValueAssertions(actual, false, effectiveSoft, false, customMatchers, cfg?.timeout),
      'expect'
    ),
    effectiveMessage
  );
}

function createExpect<M extends CustomMatchers>(
  customMatchers: M,
  cfg?: ExpectConfig
): ExpectFn<M> {
  const withDefaultPollOpts = (
    options?: { timeout?: number; intervals?: number[]; message?: string }
  ) => {
    assertSupportedOptions('expect.poll', options);
    return {
      ...(cfg?.timeout !== undefined ? { timeout: cfg.timeout } : {}),
      ...(cfg?.message !== undefined ? { message: cfg.message } : {}),
      ...(options ?? {}),
    };
  };
  const softFn = Object.assign(
    (actual: unknown, message?: unknown) => expectImpl(actual, true, message, customMatchers, cfg),
    {
      poll: <T>(
        fn: () => T | Promise<T>,
        options?: { timeout?: number; intervals?: number[]; message?: string }
      ) =>
        trackAssertions(
          makePollAssertions(fn, false, withDefaultPollOpts(options), true, customMatchers),
          'expect.poll'
        ),
    }
  ) as ExpectFn<M>['soft'];

  const fn = Object.assign(
    ((actual: unknown, message?: unknown) =>
      expectImpl(actual, false, message, customMatchers, cfg)) as ExpectFn<M>,
    {
      soft: softFn,
      poll: <T>(
        fn: () => T | Promise<T>,
        options?: { timeout?: number; intervals?: number[]; message?: string }
      ) =>
        trackAssertions(
          makePollAssertions(fn, false, withDefaultPollOpts(options), !!cfg?.soft, customMatchers),
          'expect.poll'
        ),
      configure: (options: ExpectConfig) => {
        assertSupportedOptions('expect.configure', options);
        return createExpect(customMatchers, { ...(cfg ?? {}), ...(options ?? {}) });
      },
      extend: <Added extends CustomMatchers>(matchers: Added & ThisType<ExpectMatcherState>) =>
        createExpect({ ...customMatchers, ...matchers } as Omit<M, keyof Added> & Added, cfg),
      ...asymmetricFactories,
    }
  );
  Object.defineProperty(fn, CUSTOM_MATCHERS, {
    value: customMatchers,
    enumerable: false,
    configurable: false,
    writable: false,
  });
  return fn;
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function mergeExpects<T extends readonly ExpectFn<any>[]>(
  ...expects: T
): ExpectFn<MergeExpectMatchers<T>> {
  const merged: CustomMatchers = {};
  for (const exp of expects) {
    const matchers = (exp as unknown as Record<symbol, CustomMatchers | undefined>)?.[CUSTOM_MATCHERS];
    if (matchers) {
      Object.assign(merged, matchers);
    }
  }
  return createExpect(merged as MergeExpectMatchers<T>);
}

export const expect: ExpectFn = createExpect({});
