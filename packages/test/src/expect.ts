import assert from 'node:assert/strict';
import fs from 'node:fs';
import { STATUS_CODES } from 'node:http';
import path from 'node:path';
import {
  abortableDelay,
  getPageUrlIpcCount,
  hasPageUrlListeners,
  isTestAbortedError,
  PlayRightRpcError,
  refreshPageUrls,
} from './ipc.ts';
import { hasActiveApiCallTracking, trackApiCall } from './apiCall.ts';
import { parseAriaTemplate, unshiftAriaTemplate } from './ariaTemplate.ts';
import { isLocatorLike, LocatorImpl, toStringMatcher } from './locator.ts';
import type { PageImpl } from './page.ts';
import { isPageBrand, sanitizeForFilePath } from './utils.ts';
import {
  formatAccessibilityFailure,
  formatPerformanceFailure,
  formatSecurityFailure,
  runAccessibilityAudit,
  runPerformanceBudget,
  runSecurityAudit,
} from './audits/index.ts';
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

function recordErrorMeta(err: unknown, locatorDesc?: string): never {
  const ctx = getActiveExpectContext();
  if (ctx) {
    if (locatorDesc) {
      ctx.lastFailedLocator = locatorDesc;
    }
    if (
      err instanceof PlayRightRpcError ||
      (typeof err === 'object' &&
        err !== null &&
        (err as { name?: string }).name === 'PlayRightRpcError')
    ) {
      const rpc = err as PlayRightRpcError;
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

/** The `assert_locator` payload for an inline `toMatchAriaSnapshot` template. */
function ariaSnapshotAssertion(expected: string): unknown {
  const source = unshiftAriaTemplate(expected);
  return { assert: 'to_match_aria_snapshot', template: parseAriaTemplate(source), expected: source };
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
  toBeVisible(options?: TimeoutOption): Promise<void>;
  toBeHidden(options?: TimeoutOption): Promise<void>;
  toBeEnabled(options?: TimeoutOption): Promise<void>;
  toBeDisabled(options?: TimeoutOption): Promise<void>;
  toBeChecked(options?: { checked?: boolean; timeout?: number }): Promise<void>;
  toBeFocused(options?: TimeoutOption): Promise<void>;
  toHaveText(
    expected: string | RegExp | Array<string | RegExp>,
    options?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toContainText(
    expected: string | RegExp | Array<string | RegExp>,
    options?: { ignoreCase?: boolean; timeout?: number }
  ): Promise<void>;
  toHaveValue(value: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveAttribute(
    name: string,
    value?: string | RegExp,
    options?: TimeoutOption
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
    options?: TimeoutOption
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
  customMatchers: CustomMatchers = {}
): LocatorAssertions {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;

  const runAssert = async (assertion: unknown, timeout?: number) => {
    if (!soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      await loc.client.send(loc.sessionId, 'assert_locator', {
        locator: loc.chain,
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout,
      });
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      try {
        recordErrorMeta(err, loc.describe());
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };

  /**
   * Retries `read` until `accept(value)` agrees with the assertion (or its negation) or the
   * timeout passes; a missing element counts as "not yet" (see below for `.not.`).
   */
  const runPolled = async <T>(
    label: string,
    expectedDesc: string,
    read: () => Promise<T>,
    accept: (value: T) => boolean,
    timeout?: number
  ) => {
    const ctx = getActiveExpectContext();
    if (!soft) clearTransientErrorMeta(ctx);
    const budget = timeout ?? defaultTimeout;
    const deadline = Date.now() + budget;
    let received = 'element not found';
    for (;;) {
      try {
        const value = await read();
        received = fmtValue(value);
        if (accept(value) !== negate) return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        const code = (err as { code?: string }).code;
        if (code !== 'ELEMENT_NOT_FOUND') {
          try {
            recordErrorMeta(err, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
            return;
          }
        }
        // As in Playwright: an element that is not there is not in the viewport, so
        // `.not.toBeInViewport()` holds. For every other assertion a locator that matches
        // nothing fails in both directions (a mistyped selector must not turn `.not.` green).
        if (code === 'ELEMENT_NOT_FOUND' && negate && label.startsWith('toBeInViewport')) return;
        received = 'element not found';
      }
      if (Date.now() >= deadline) break;
      await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
    }
    if (ctx) {
      ctx.lastFailedLocator = loc.describe();
      ctx.lastExpected = negate ? `not ${expectedDesc}` : expectedDesc;
      ctx.lastActual = received;
    }
    handleSoftOrThrow(
      new Error(
        `expect(locator).${negate ? 'not.' : ''}${label} failed after ${budget}ms\n\nExpected: ${negate ? 'not ' : ''}${expectedDesc}\nReceived: ${received}`
      ),
      soft
    );
  };

  const rawValueBase = makeValueAssertions(loc, negate, soft, false, {}) as unknown as Record<string, unknown>;
  const valueBase: Record<string, unknown> = {};
  for (const k of Object.keys(rawValueBase)) {
    if (k !== 'not' && k !== 'resolves' && k !== 'rejects') valueBase[k] = rawValueBase[k];
  }
  return attachCustomMatchers(
    {
      ...(valueBase as unknown as Omit<ValueAssertions, 'not' | 'resolves' | 'rejects'>),
      get not() {
        return makeLocatorAssertions(loc, !negate, soft, customMatchers);
      },
    toBeInViewport: (opts) => {
      const ratio = opts?.ratio;
      return runPolled<number>(
        'toBeInViewport()',
        ratio === undefined ? 'viewport ratio > 0' : `viewport ratio >= ${ratio}`,
        () => loc.evaluateImmediate<number>(VIEWPORT_RATIO_FN, undefined),
        (seen) => (ratio === undefined || ratio === 0 ? seen > 0 : seen >= ratio - 1e-9),
        opts?.timeout
      );
    },
    toHaveCSS: (name, value, opts) =>
      runPolled<string>(
        `toHaveCSS(${JSON.stringify(name)})`,
        fmtValue(value),
        () =>
          loc.evaluateImmediate<string, string>(
            '(el, prop) => getComputedStyle(el).getPropertyValue(prop)',
            name
          ),
        (seen) =>
          value instanceof RegExp
            ? new RegExp(value.source, value.flags.replace(/g/g, '')).test(seen)
            : seen === value,
        opts?.timeout
      ),
    toBeVisible: (opts) => runAssert({ assert: 'to_be_visible' }, opts?.timeout),
    toBeHidden: (opts) => runAssert({ assert: 'to_be_hidden' }, opts?.timeout),
    toBeEnabled: (opts) => runAssert({ assert: 'to_be_enabled' }, opts?.timeout),
    toBeDisabled: (opts) => runAssert({ assert: 'to_be_disabled' }, opts?.timeout),
    toBeChecked: (opts) =>
      runAssert(
        { assert: 'to_be_checked', checked: opts?.checked ?? true },
        opts?.timeout
      ),
    toBeFocused: (opts) => runAssert({ assert: 'to_be_focused' }, opts?.timeout),
    toHaveText: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, true)
      );
      return runAssert(
        {
          assert: 'to_have_text',
          expected: matchers,
          use_inner_text: !!opts?.useInnerText,
          ignore_case: !!opts?.ignoreCase,
          match_all: matchAll,
        },
        opts?.timeout
      );
    },
    toContainText: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, false)
      );
      return runAssert(
        {
          assert: 'to_contain_text',
          expected: matchers,
          ignore_case: !!opts?.ignoreCase,
          match_all: matchAll,
        },
        opts?.timeout
      );
    },
    toHaveValue: (value, opts) =>
      runAssert(
        { assert: 'to_have_value', expected: toStringMatcher(value, true) },
        opts?.timeout
      ),
    toHaveAttribute: (name, value, opts) =>
      runAssert(
        {
          assert: 'to_have_attribute',
          name,
          expected:
            value !== undefined ? toStringMatcher(value, true) : undefined,
        },
        opts?.timeout
      ),
    toHaveClass: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, true)
      );
      return runAssert(
        { assert: 'to_have_class', expected: matchers, match_all: matchAll },
        opts?.timeout
      );
    },
    toContainClass: (expected, opts) => {
      if (Array.isArray(expected)) {
        const requiredLists = expected.map((e) => e.trim().split(/\s+/).filter(Boolean));
        return runPolled<string[]>(
          `toContainClass(${fmtValue(expected)})`,
          fmtValue(expected),
          () =>
            loc.evaluateAll<string[]>(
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
      return runPolled<string>(
        `toContainClass(${fmtValue(expected)})`,
        fmtValue(expected),
        () =>
          loc.evaluateImmediate<string>(
            '(el) => typeof el.className === "string" ? el.className : (el.getAttribute("class") ?? "")',
            undefined
          ),
        (seen) => {
          const actual = new Set(seen.trim().split(/\s+/).filter(Boolean));
          return required.every((cls) => actual.has(cls));
        },
        opts?.timeout
      );
    },
    toHaveCount: (count, opts) =>
      runAssert({ assert: 'to_have_count', count }, opts?.timeout),
    toBeEmpty: (opts) => runAssert({ assert: 'to_be_empty' }, opts?.timeout),
    toBeAttached: (opts) =>
      runAssert({ assert: 'to_be_attached', attached: opts?.attached ?? true }, opts?.timeout),
    toBeEditable: (opts) =>
      runAssert({ assert: 'to_be_editable', editable: opts?.editable ?? true }, opts?.timeout),
    toHaveId: (id, opts) =>
      runAssert({ assert: 'to_have_id', expected: toStringMatcher(id, true) }, opts?.timeout),
    toHaveValues: (values, opts) =>
      runAssert(
        { assert: 'to_have_values', expected: values.map((v) => toStringMatcher(v, true)) },
        opts?.timeout
      ),
    toHaveAccessibleName: (name, opts) =>
      runAssert(
        {
          assert: 'to_have_accessible_name',
          expected: toStringMatcher(name, true),
          ignore_case: !!opts?.ignoreCase,
        },
        opts?.timeout
      ),
    toHaveAccessibleDescription: (description, opts) =>
      runAssert(
        {
          assert: 'to_have_accessible_description',
          expected: toStringMatcher(description, true),
          ignore_case: !!opts?.ignoreCase,
        },
        opts?.timeout
      ),
    toHaveAccessibleErrorMessage: (errorMessage, opts) =>
      runAssert(
        {
          assert: 'to_have_accessible_error_message',
          expected: toStringMatcher(errorMessage, true),
          ignore_case: !!opts?.ignoreCase,
        },
        opts?.timeout
      ),
    toHaveRole: (role, opts) =>
      runAssert({ assert: 'to_have_role', role }, opts?.timeout),
    toHaveJSProperty: (name, value, opts) =>
      runPolled<unknown>(
        `toHaveJSProperty(${JSON.stringify(name)})`,
        fmtValue(value),
        async () => {
          const res = await loc.evaluateImmediate<unknown, string>(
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
      ),
    toMatchAriaSnapshot: async (expectedOrOpts?: string | AriaSnapshotOptions, opts?: TimeoutOption) => {
      const ctx = getActiveExpectContext();
      if (typeof expectedOrOpts === 'string') {
        let assertion: unknown;
        try {
          assertion = ariaSnapshotAssertion(expectedOrOpts);
        } catch (err) {
          if (!soft) clearTransientErrorMeta(ctx);
          const detail = err instanceof Error ? err.message : String(err);
          const wrapped = new Error(
            `expect(locator).${negate ? 'not.' : ''}toMatchAriaSnapshot(expected) failed\n\nError: ${detail}`
          );
          try {
            recordErrorMeta(wrapped, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
          }
          return;
        }
        return runAssert(assertion, opts?.timeout);
      }

      if (
        expectedOrOpts !== undefined &&
        (typeof expectedOrOpts !== 'object' || expectedOrOpts === null || Array.isArray(expectedOrOpts))
      ) {
        if (!soft) clearTransientErrorMeta(ctx);
        const wrapped = new Error(
          `expect(locator).${negate ? 'not.' : ''}toMatchAriaSnapshot() failed\n\nError: expected argument must be a YAML template string or an options object { name?, timeout? }`
        );
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }

      if (negate) {
        if (!soft) clearTransientErrorMeta(ctx);
        handleSoftOrThrow(
          new Error('expect(locator).not.toMatchAriaSnapshot() cannot be used with snapshot files (.aria.yml)'),
          soft
        );
        return;
      }

      const fileOpts = expectedOrOpts as AriaSnapshotOptions | undefined;
      const timeout = fileOpts?.timeout ?? opts?.timeout ?? defaultTimeout;

      let snapshotPath: string;
      try {
        snapshotPath = resolveAriaSnapshotPath(fileOpts?.name, ctx);
      } catch (err) {
        if (!soft) clearTransientErrorMeta(ctx);
        const detail = err instanceof Error ? err.message : String(err);
        const wrapped = new Error(`expect(locator).toMatchAriaSnapshot() failed\n\nError: ${detail}`);
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }

      if (!soft) clearTransientErrorMeta(ctx);

      const writeActualSnapshot = async (): Promise<void> => {
        const actual = await loc.ariaSnapshot({ timeout });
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
            recordErrorMeta(err, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
          }
          return;
        }
        if (ctx?.updateSnapshots) {
          return;
        }
        handleSoftOrThrow(
          new Error(`A snapshot doesn't exist at ${snapshotPath}, writing actual.`),
          soft
        );
        return;
      }

      const fileContent = fs.readFileSync(snapshotPath, 'utf8');
      let assertion: unknown;
      try {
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
              recordErrorMeta(writeErr, loc.describe());
            } catch (recorded) {
              handleSoftOrThrow(recorded, soft);
            }
          }
          return;
        }
        const detail = err instanceof Error ? err.message : String(err);
        const wrapped = new Error(
          `expect(locator).toMatchAriaSnapshot() failed\n\nSnapshot: ${snapshotPath}\nError: ${detail}`
        );
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }

      try {
        await loc.client.send(loc.sessionId, 'assert_locator', {
          locator: loc.chain,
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
              recordErrorMeta(writeErr, loc.describe());
            } catch (recorded) {
              handleSoftOrThrow(recorded, soft);
            }
          }
          return;
        }
        if (err instanceof Error && !err.message.includes(snapshotPath)) {
          err.message = `${err.message}\n\nSnapshot: ${snapshotPath}`;
        }
        try {
          recordErrorMeta(err, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
      }
    },
    toMatchScreenshot: (nameOrOpts, opts) =>
      runMatchScreenshot(
        loc.client,
        loc.sessionId,
        loc,
        nameOrOpts,
        opts,
        negate,
        soft
      ),
    toHaveScreenshot: (nameOrOpts, opts) =>
      runMatchScreenshot(
        loc.client,
        loc.sessionId,
        loc,
        nameOrOpts,
        opts,
        negate,
        soft
      ),
    toPassAccessibilityAudit: async (opts) => {
      if (!soft) clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runAccessibilityAudit(loc as unknown as Locator, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const maxV = opts?.maxViolations ?? 0;
          const msg = negate
            ? `expect(locator).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}`
            : formatAccessibilityFailure(result, maxV);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft) throw err;
        handleSoftOrThrow(err, true);
      }
    },
    },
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
  customMatchers: CustomMatchers = {}
): PageAssertions {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;

  /** True when the assertion passed, along with whether the reply already stamped `page_url`. */
  const runAssert = async (
    assertion: unknown,
    timeout?: number
  ): Promise<{ passed: boolean; hasPageUrl: boolean }> => {
    if (!soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      const resp = await page.client.send(page.sessionId, 'assert_page', {
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout,
      });
      return { passed: true, hasPageUrl: Boolean(resp.page_url) };
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      try {
        recordErrorMeta(err, 'page');
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
      return { passed: false, hasPageUrl: false };
    }
  };

  /**
   * Actions no longer wait for navigations the page starts later: once the URL assertion saw
   * one, `page.url()` reports it too, as in Playwright.
   */
  const syncPageUrl = async () => {
    try {
      const resp = await page.client.send(page.sessionId, 'locator_query', {
        query: { query: 'page_url' },
      });
      if (resp.data?.payload) page.setKnownUrl(String(resp.data.payload));
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
    }
  };

  const rawValueBase = makeValueAssertions(page, negate, soft, false, {}) as unknown as Record<string, unknown>;
  const valueBase: Record<string, unknown> = {};
  for (const k of Object.keys(rawValueBase)) {
    if (k !== 'not' && k !== 'resolves' && k !== 'rejects') valueBase[k] = rawValueBase[k];
  }
  return attachCustomMatchers(
    {
      ...(valueBase as unknown as Omit<ValueAssertions, 'not' | 'resolves' | 'rejects'>),
      get not() {
        return makePageAssertions(page, !negate, soft, customMatchers);
      },
    toMatchAriaSnapshot: (expectedOrOpts?: string | AriaSnapshotOptions, opts?: TimeoutOption) =>
      makeLocatorAssertions(page.locator('body') as unknown as LocatorImpl, negate, soft).toMatchAriaSnapshot(
        expectedOrOpts as never,
        opts
      ),
    toHaveURL: (urlOrRegExp, opts) => {
      if (typeof urlOrRegExp === 'function') {
        const predicate = urlOrRegExp;
        return (async () => {
          if (!soft) clearTransientErrorMeta(getActiveExpectContext());
          const deadline = Date.now() + (opts?.timeout ?? defaultTimeout);
          let last = '';
          for (;;) {
            let ok = false;
            try {
              const resp = await page.client.send(page.sessionId, 'locator_query', {
                query: { query: 'page_url' },
              });
              last = String(resp.data?.payload ?? '');
              ok = !!predicate(new URL(last));
            } catch (err) {
              if (isTestAbortedError(err)) throw err;
              // Mid-navigation read or a URL the predicate rejects: try again.
              ok = false;
            }
            if (ok !== negate) {
              if (ok) page.setKnownUrl(last);
              return;
            }
            if (Date.now() >= deadline) break;
            await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
          }
          const ctx = getActiveExpectContext();
          if (ctx) {
            ctx.lastFailedLocator = 'page';
            ctx.lastExpected = `${negate ? 'not ' : ''}URL accepted by the predicate`;
            ctx.lastActual = last;
          }
          handleSoftOrThrow(
            new Error(
              `expect(page).${negate ? 'not.' : ''}toHaveURL(predicate) failed\nReceived: ${last}`
            ),
            soft
          );
        })();
      }
      const resolved =
        typeof urlOrRegExp === 'string' &&
        page.baseURL &&
        !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(urlOrRegExp)
          ? new URL(urlOrRegExp, page.baseURL).toString()
          : urlOrRegExp;
      return (async () => {
        const { passed, hasPageUrl } = await runAssert(
          { assert: 'to_have_url', expected: toStringMatcher(resolved, true) },
          opts?.timeout
        );
        if (passed && !negate && !hasPageUrl) await syncPageUrl();
      })();
    },
    toHaveTitle: async (titleOrRegExp, opts) => {
      await runAssert(
        {
          assert: 'to_have_title',
          expected: toStringMatcher(titleOrRegExp, true),
        },
        opts?.timeout
      );
    },
    toMatchScreenshot: (nameOrOpts, opts) =>
      runMatchScreenshot(
        page.client,
        page.sessionId,
        undefined,
        nameOrOpts,
        opts,
        negate,
        soft
      ),
    toHaveScreenshot: (nameOrOpts, opts) =>
      runMatchScreenshot(
        page.client,
        page.sessionId,
        undefined,
        nameOrOpts,
        opts,
        negate,
        soft
      ),
    toPassAccessibilityAudit: async (opts) => {
      if (!soft) clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runAccessibilityAudit(page as unknown as Page, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const maxV = opts?.maxViolations ?? 0;
          const msg = negate
            ? `expect(page).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}`
            : formatAccessibilityFailure(result, maxV);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft) throw err;
        handleSoftOrThrow(err, true);
      }
    },
    toMeetPerformanceBudget: async (budget) => {
      if (!soft) clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runPerformanceBudget(page as unknown as Page, budget);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const msg = negate
            ? `expect(page).not.toMeetPerformanceBudget() failed: all metrics stayed within budget on ${result.metrics.url}`
            : formatPerformanceFailure(result);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft) throw err;
        handleSoftOrThrow(err, true);
      }
    },
    toPassSecurityAudit: async (opts) => {
      if (!soft) clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runSecurityAudit(page as unknown as Page, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const sev = opts?.failOnSeverity ?? 'high';
          const msg = negate
            ? `expect(page).not.toPassSecurityAudit() failed: expected security findings at severity >= ${sev}, but found 0 on ${result.url}`
            : formatSecurityFailure(result, sev);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft) throw err;
        handleSoftOrThrow(err, true);
      }
    },
    },
    page,
    negate,
    soft,
    false,
    customMatchers
  );
}

async function runMatchScreenshot(
  client: PageImpl['client'],
  sessionId: string,
  locator: LocatorImpl | undefined,
  nameOrOpts?: string | VisualDiffOptions,
  maybeOpts?: VisualDiffOptions,
  negate = false,
  soft = false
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

  const specFile = ctx?.testInfo.file ?? 'default.spec.ts';
  const specDir = path.dirname(specFile);
  const specBase = path.basename(specFile);
  const engine = ctx?.engine ?? 'chromium';
  const snapshotDir = ctx?.snapshotDir ?? '__screenshots__';
  const safeName = rawName
    .replace(/\.(png|webp)$/i, '')
    .replace(/[^a-zA-Z0-9._-]+/g, '-');
  let baselinePath: string;
  let playwrightBaselinePath: string | undefined;
  if (ctx?.hasSnapshotPathTemplate && typeof ctx.testInfo.snapshotPath === 'function') {
    const nameWithExt = /\.[a-zA-Z0-9]+$/.test(rawName) ? rawName : `${rawName}.png`;
    baselinePath = ctx.testInfo.snapshotPath(nameWithExt);
  } else {
    baselinePath = path.join(
      specDir,
      snapshotDir,
      specBase,
      `${engine}-${safeName}.webp`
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

  try {
    await client.send(sessionId, 'match_screenshot', {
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
    });
  } catch (err) {
    try {
      recordErrorMeta(err, locator ? locator.describe() : 'page.toMatchScreenshot');
    } catch (recorded) {
      handleSoftOrThrow(recorded, soft);
    }
  }
}

function makeValueAssertions(
  actual: unknown,
  negate: boolean,
  soft = false,
  inPoll = false,
  customMatchers: CustomMatchers = {}
): ValueAssertions {
  const check = (cond: boolean, message: string) => {
    const ctx = getActiveExpectContext();
    if (!soft && !inPoll) {
      clearTransientErrorMeta(ctx);
    }
    const ok = negate ? !cond : cond;
    if (!ok) {
      if (ctx && !inPoll) {
        try {
          ctx.lastActual = JSON.stringify(actual);
        } catch {
          ctx.lastActual = String(actual);
        }
      }
      const err = new Error(negate ? `Expected NOT: ${message}` : message);
      handleSoftOrThrow(err, soft);
    }
  };

  const isDeepEqual = (a: unknown, b: unknown, strict: boolean): boolean => {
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
  };

  /** Equality-style matchers: report expected and received as data, not buried in a diff. */
  const equality = (matcher: string, expected: unknown, equal: boolean) => {
    const ctx = getActiveExpectContext();
    if (!soft && !inPoll) clearTransientErrorMeta(ctx);
    if (equal !== negate) return;
    if (ctx && !inPoll) {
      ctx.lastExpected = `${negate ? 'not ' : ''}${fmtValue(expected)}`;
      ctx.lastActual = fmtValue(actual);
    }
    const err = new Error(
      `expect(received).${negate ? 'not.' : ''}${matcher}(expected)\n` +
        `Expected: ${negate ? 'not ' : ''}${fmtValue(expected)}\n` +
        `Received: ${fmtValue(actual)}`
    );
    handleSoftOrThrow(err, soft);
  };

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const runToThrow = (
    matcher: 'toThrow' | 'toThrowError',
    expected?: string | RegExp | Error | (new (...args: any[]) => unknown)
  ) => {
    if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
    if (typeof actual !== 'function') {
      handleSoftOrThrow(new Error(`expect(fn).${matcher}() requires a function`), soft);
      return;
    }
    let threw: unknown = undefined;
    let didThrow = false;
    try {
      (actual as () => unknown)();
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
    if (!negate) {
      if (!didThrow) {
        handleSoftOrThrow(new Error('Expected function to throw, but it did not'), soft);
        return;
      }
      if (!matchesExpected(threw)) {
        const msg = threw instanceof Error ? threw.message : String(threw);
        handleSoftOrThrow(
          new Error(`Expected thrown error ${JSON.stringify(msg)} to match ${String(expected)}`),
          soft
        );
      }
    } else if (didThrow && matchesExpected(threw)) {
      handleSoftOrThrow(
        new Error(
          `Expected function not to throw matching ${expected ?? 'any'}, but threw ${String(threw)}`
        ),
        soft
      );
    }
  };

  const makePromiseAssertions = (
    mode: 'resolves' | 'rejects',
    pNegate: boolean
  ): PromiseValueAssertions => {
    const target: Record<string, unknown> = {};
    return new Proxy(target, {
      get(_t, prop) {
        if (prop === 'then') return undefined;
        if (prop === 'not') {
          return makePromiseAssertions(mode, !pNegate);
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
              new Error(`expect(promise).resolves.${prop}() failed: promise rejected with ${fmtValue(settledVal)}`),
              soft
            );
            return;
          }
          if (mode === 'rejects' && !didReject) {
            handleSoftOrThrow(
              new Error(`expect(promise).rejects.${prop}() failed: promise resolved with ${fmtValue(settledVal)}`),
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
          const inner = makeValueAssertions(subject, pNegate, soft, false, customMatchers) as unknown as Record<
            string,
            unknown
          >;
          const fn = inner[prop];
          if (typeof fn !== 'function') {
            throw new TypeError(`expect(promise).${mode}.${prop} is not a function`);
          }
          await (fn as (...a: unknown[]) => unknown)(...args);
        };
      },
    }) as unknown as PromiseValueAssertions;
  };

  return attachCustomMatchers(
    {
      get not() {
        return makeValueAssertions(actual, !negate, soft, inPoll, customMatchers);
      },
      get resolves() {
        return makePromiseAssertions('resolves', negate);
      },
      get rejects() {
        return makePromiseAssertions('rejects', negate);
      },
    toBe(expected) {
      equality('toBe', expected, Object.is(actual, expected));
    },
    toEqual(expected) {
      equality('toEqual', expected, isDeepEqual(actual, expected, false));
    },
    toStrictEqual(expected) {
      equality('toStrictEqual', expected, isDeepEqual(actual, expected, true));
    },
    toMatchObject(expected) {
      equality('toMatchObject', expected, matchesObjectSubset(actual, expected));
    },
    toContain(expected) {
      const has =
        typeof actual === 'string'
          ? actual.includes(String(expected))
          : Array.isArray(actual)
            ? actual.includes(expected)
            : actual instanceof Set
              ? actual.has(expected)
              : false;
      check(has, `Expected ${fmtValue(actual)} to contain ${fmtValue(expected)}`);
    },
    toMatch(expected) {
      const str = String(actual);
      let ok: boolean;
      if (expected instanceof RegExp) {
        expected.lastIndex = 0;
        ok = expected.test(str);
      } else {
        ok = str.includes(expected);
      }
      check(ok, `Expected ${JSON.stringify(str)} to match ${String(expected)}`);
    },
    toBeTruthy() {
      check(Boolean(actual), `Expected ${fmtValue(actual)} to be truthy`);
    },
    toBeFalsy() {
      check(!actual, `Expected ${fmtValue(actual)} to be falsy`);
    },
    toBeNull() {
      check(actual === null, `Expected ${fmtValue(actual)} to be null`);
    },
    toBeUndefined() {
      check(actual === undefined, `Expected ${fmtValue(actual)} to be undefined`);
    },
    toBeDefined() {
      check(actual !== undefined, 'Expected value to be defined');
    },
    toBeNaN() {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      const pass = Number.isNaN(actual);
      if (pass !== negate) return;
      if (ctx && !inPoll) {
        ctx.lastExpected = negate ? 'not NaN' : 'NaN';
        ctx.lastActual = fmtValue(actual);
      }
      handleSoftOrThrow(
        new Error(
          `expect(received).${negate ? 'not.' : ''}toBeNaN()\n\n` +
            `Expected: ${negate ? 'not ' : ''}NaN\n` +
            `Received: ${fmtValue(actual)}`
        ),
        soft
      );
    },
    toBeInstanceOf(expected) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      const head = `expect(received).${negate ? 'not.' : ''}toBeInstanceOf(expected)`;
      if (typeof expected !== 'function') {
        const type =
          expected === null ? 'null' : Array.isArray(expected) ? 'array' : typeof expected;
        handleSoftOrThrow(
          new Error(
            `${head}\n\nMatcher error: expected value must be a prototype function\n\n` +
              (expected === null || expected === undefined ? '' : `Expected has type:  ${type}\n`) +
              `Expected has value: ${fmtValue(expected)}`
          ),
          soft
        );
        return;
      }
      let pass: boolean;
      try {
        pass = actual instanceof (expected as new (...args: unknown[]) => unknown);
      } catch (err) {
        handleSoftOrThrow(err, soft);
        return;
      }
      if (pass !== negate) return;
      const expectedName = (expected as { name?: string }).name || 'Function';
      const receivedCtorName =
        actual !== null && actual !== undefined && typeof (actual as { constructor?: { name?: string } }).constructor === 'function'
          ? (actual as { constructor: { name?: string } }).constructor.name || 'Function'
          : undefined;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? 'not ' : ''}${expectedName}`;
        ctx.lastActual = receivedCtorName ?? fmtValue(actual);
      }
      const receivedLine = receivedCtorName
        ? `Received constructor: ${receivedCtorName}`
        : `Received value: ${fmtValue(actual)}`;
      handleSoftOrThrow(
        new Error(
          `${head}\n\n` +
            `Expected constructor: ${negate ? 'not ' : ''}${expectedName}\n` +
            (negate ? '' : `${receivedLine}`)
        ),
        soft
      );
    },
    toBeGreaterThan(n) {
      check(Number(actual) > n, `Expected ${actual} > ${n}`);
    },
    toBeGreaterThanOrEqual(n) {
      check(Number(actual) >= n, `Expected ${actual} >= ${n}`);
    },
    toBeLessThan(n) {
      check(Number(actual) < n, `Expected ${actual} < ${n}`);
    },
    toBeLessThanOrEqual(n) {
      check(Number(actual) <= n, `Expected ${actual} <= ${n}`);
    },
    toBeCloseTo(expected, numDigits) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      // `numDigits` in the API, "precision" in Jest's messages.
      const precision = numDigits ?? 2;
      const head =
        `expect(received).${negate ? 'not.' : ''}toBeCloseTo(expected` +
        `${numDigits === undefined ? '' : ', precision'})`;
      // Jest prints -0 as `-0`, other numbers as JavaScript does.
      const fmtNumber = (n: number) => (Object.is(n, -0) ? '-0' : String(n));
      for (const [name, value] of [['received', actual], ['expected', expected]] as const) {
        if (typeof value === 'number') continue;
        const label = name === 'received' ? 'Received' : 'Expected';
        const type = value === null ? 'null' : Array.isArray(value) ? 'array' : typeof value;
        handleSoftOrThrow(
          new Error(
            `${head}\n\nMatcher error: ${name} value must be a number\n\n` +
              (value === null || value === undefined ? '' : `${label} has type:  ${type}\n`) +
              `${label} has value: ${fmtValue(value)}`
          ),
          soft
        );
        return;
      }
      const received = actual as number;
      const { pass, receivedDiff, expectedDiff } = closeTo(expected, received, precision);
      if (pass !== negate) return;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? 'not ' : ''}${fmtNumber(expected)}`;
        ctx.lastActual = fmtNumber(received);
      }
      const receivedDiffStr = fmtNumber(receivedDiff);
      const expectedDiffStr = receivedDiffStr.includes('e')
        ? expectedDiff.toExponential(0)
        : precision >= 0 && precision < 20
          ? expectedDiff.toFixed(precision + 1)
          : fmtNumber(expectedDiff);
      const pad = negate ? '    ' : '';
      const diffs =
        `Expected precision:  ${pad}  ${precision}\n` +
        `Expected difference: ${negate ? 'not ' : ''}< ${expectedDiffStr}\n` +
        `Received difference: ${pad}  ${receivedDiffStr}`;
      const body = negate
        ? `Expected: not ${fmtNumber(expected)}\n` +
          (receivedDiff === 0 ? '' : `Received:     ${fmtNumber(received)}\n\n${diffs}`)
        : `Expected: ${fmtNumber(expected)}\nReceived: ${fmtNumber(received)}\n\n${diffs}`;
      handleSoftOrThrow(new Error(`${head}\n\n${body}`), soft);
    },
    toHaveLength(len) {
      const actualLen = (actual as { length?: number })?.length;
      check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
    },
    toHaveProperty(keyPath, ...rest) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      const hasExpectedValue = rest.length > 0;
      const expectedValue = rest[0];
      const head =
        `expect(received).${negate ? 'not.' : ''}toHaveProperty(path` +
        `${hasExpectedValue ? ', value' : ''})`;
      if (typeof keyPath !== 'string' && !Array.isArray(keyPath)) {
        const type =
          keyPath === null ? 'null' : typeof keyPath;
        handleSoftOrThrow(
          new Error(
            `${head}\n\nMatcher error: expected path must be a string or array\n\n` +
              (keyPath === null || keyPath === undefined ? '' : `Expected has type:  ${type}\n`) +
              `Expected has value: ${fmtValue(keyPath)}`
          ),
          soft
        );
        return;
      }
      const segments = parsePropertyPath(keyPath);
      const { hasEndProp, value: propValue } = getPropertyPath(actual, segments);
      const pass = hasEndProp && (!hasExpectedValue || recursiveEquals(propValue, expectedValue));
      if (pass !== negate) return;
      if (ctx && !inPoll) {
        ctx.lastExpected = hasExpectedValue
          ? `${negate ? 'not ' : ''}${fmtValue(keyPath)} = ${fmtValue(expectedValue)}`
          : `${negate ? 'not ' : ''}${fmtValue(keyPath)}`;
        ctx.lastActual = hasEndProp ? fmtValue(propValue) : fmtValue(actual);
      }
      const lines = [
        head,
        '',
        `Expected path: ${negate ? 'not ' : ''}${fmtValue(keyPath)}`,
      ];
      if (hasExpectedValue) {
        lines.push(`Expected value: ${negate ? 'not ' : ''}${fmtValue(expectedValue)}`);
      }
      if (hasEndProp) {
        lines.push(`Received value: ${fmtValue(propValue)}`);
      } else {
        lines.push(`Received value: ${fmtValue(actual)}`);
      }
      handleSoftOrThrow(new Error(lines.join('\n')), soft);
    },
    toThrow(expected) {
      runToThrow('toThrow', expected);
    },
    toThrowError(expected) {
      runToThrow('toThrowError', expected);
    },
    toContainEqual(expected) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      const head = `expect(received).${negate ? 'not.' : ''}toContainEqual(expected) // deep equality`;
      if (actual === null || actual === undefined) {
        handleSoftOrThrow(
          new Error(
            `${head}\n\nMatcher error: received value must not be null nor undefined\n\nReceived has value: ${fmtValue(actual)}`
          ),
          soft
        );
        return;
      }
      let items: unknown[];
      try {
        items = Array.from(actual as Iterable<unknown>);
      } catch {
        items = [];
      }
      const found = items.some((item) => recursiveEquals(item, expected));
      if (found !== negate) return;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? 'not ' : ''}${fmtValue(expected)}`;
        ctx.lastActual = fmtValue(actual);
      }
      handleSoftOrThrow(
        new Error(
          `${head}\n\nExpected value: ${negate ? 'not ' : ''}${fmtValue(expected)}\n` +
            `Received array: ${negate ? '    ' : ''}${fmtValue(actual instanceof Set ? [...actual] : actual)}`
        ),
        soft
      );
    },
    toMatchSnapshot(
      nameOrOptions?:
        | string
        | string[]
        | { name?: string | string[]; maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number },
      _options?: { maxDiffPixels?: number; maxDiffPixelRatio?: number; threshold?: number }
    ) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
      if (negate) {
        handleSoftOrThrow(
          new Error('expect(received).not.toMatchSnapshot() cannot be used with .not'),
          soft
        );
        return;
      }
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
          soft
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
          soft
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
        if (ctx && !inPoll) {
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
          soft
        );
      } else {
        if (ctx && !inPoll) {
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
          soft
        );
      }
    },
    async toBeOK() {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll) clearTransientErrorMeta(ctx);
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
          soft
        );
        return;
      }
      const ok = !!response.ok();
      if (ok !== negate) return;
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
      if (ctx && !inPoll) {
        ctx.lastExpected = negate ? 'not OK (status outside 200-299)' : 'OK (status 200-299)';
        ctx.lastActual = received;
      }
      handleSoftOrThrow(
        new Error(
          `expect(response).${negate ? 'not.' : ''}toBeOK() failed\n\n` +
            `Call log:\n→ ${url}\n← ${received}` +
            (bodyText === null ? '' : `\n\nResponse text:\n${bodyText}`)
        ),
        soft
      );
    },
    async toPass(options) {
      if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
      if (typeof actual !== 'function') {
        handleSoftOrThrow(new Error('expect(fn).toPass() requires a function'), soft);
        return;
      }
      const defaults = getActiveExpectContext()?.defaultToPass;
      const timeout = options?.timeout ?? defaults?.timeout ?? 0;
      const intervals = options?.intervals ?? defaults?.intervals ?? [100, 250, 500, 1000];
      // `0`: no deadline of its own; the test's timeout stops the loop.
      const deadline = timeout > 0 ? Date.now() + timeout : Number.POSITIVE_INFINITY;
      let attempt = 0;
      let lastError: unknown;
      for (;;) {
        try {
          await (actual as () => unknown)();
          lastError = undefined;
          if (!negate) return;
        } catch (err) {
          if (isTestAbortedError(err)) throw err;
          lastError = err;
          if (negate) return;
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
      handleSoftOrThrow(new Error(message), soft);
    },
    },
    actual,
    negate,
    soft,
    inPoll,
    customMatchers
  );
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
  const pollRun = async (op: (v: Record<string, unknown>) => unknown): Promise<void> => {
    const ctx = getActiveExpectContext();
    if (!soft) {
      clearTransientErrorMeta(ctx);
    }
    const timeout = options?.timeout ?? ctx?.defaultExpectTimeout ?? 5000;
    const intervals = options?.intervals ?? [50, 100, 150];
    const deadline = Date.now() + timeout;
    let attempt = 0;
    let lastErr: unknown;
    let lastVal: unknown;
    let fnDidIpc = false;
    const evaluateOnce = async (): Promise<void> => {
      const val = await fn();
      lastVal = val;
      const assertions = makeValueAssertions(val, negate, false, true, customMatchers);
      await op(assertions as unknown as Record<string, unknown>);
    };
    while (true) {
      // Only ping open pages when a previous iteration showed `fn()` does not issue IPCs of
      // its own (e.g. `expect.poll(() => page.url())`); skip completely when no page is open.
      if (attempt > 0 && !fnDidIpc && hasPageUrlListeners()) {
        await refreshPageUrls();
      }
      // Snapshot the IPC counter AFTER our own `refreshPageUrls()` ping so only IPCs made by
      // `fn()` itself mark `fnDidIpc = true`.
      const ipcBefore = getPageUrlIpcCount();
      try {
        await evaluateOnce();
        return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        if (getPageUrlIpcCount() > ipcBefore) {
          fnDidIpc = true;
          lastErr = err;
        } else if (attempt === 0 && hasPageUrlListeners()) {
          // First sync failure without any IPC: refresh `page.url()` once immediately so a
          // redirect that already happened before `expect.poll` does not pay an interval sleep.
          try {
            await refreshPageUrls();
            await evaluateOnce();
            return;
          } catch (retryErr) {
            if (isTestAbortedError(retryErr)) throw retryErr;
            lastErr = retryErr;
          }
        } else {
          lastErr = err;
        }
      }
      if (Date.now() >= deadline) {
        if (ctx && !soft) {
          try {
            ctx.lastActual = JSON.stringify(lastVal);
          } catch {
            ctx.lastActual = String(lastVal);
          }
        }
        const terminalErr = options?.message
          ? new Error(`${options.message}: ${lastErr instanceof Error ? lastErr.message : String(lastErr)}`)
          : lastErr;
        if (soft) {
          handleSoftOrThrow(terminalErr, true);
          return;
        }
        throw terminalErr;
      }
      const waitMs = intervals[Math.min(attempt++, intervals.length - 1)] ?? 100;
      await abortableDelay(Math.min(waitMs, Math.max(1, deadline - Date.now())));
    }
  };

  const assertions: PollValueAssertions = {
    get not() {
      return makePollAssertions(fn, !negate, options, soft, customMatchers);
    },
    toBe: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toBe(expected)),
    toEqual: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toEqual(expected)),
    toStrictEqual: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toStrictEqual(expected)),
    toContain: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toContain(expected)),
    toMatch: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toMatch(expected)),
    toBeTruthy: () => pollRun((v) => (v as unknown as ValueAssertions).toBeTruthy()),
    toBeFalsy: () => pollRun((v) => (v as unknown as ValueAssertions).toBeFalsy()),
    toBeNull: () => pollRun((v) => (v as unknown as ValueAssertions).toBeNull()),
    toBeUndefined: () => pollRun((v) => (v as unknown as ValueAssertions).toBeUndefined()),
    toBeDefined: () => pollRun((v) => (v as unknown as ValueAssertions).toBeDefined()),
    toBeNaN: () => pollRun((v) => (v as unknown as ValueAssertions).toBeNaN()),
    toBeInstanceOf: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toBeInstanceOf(expected)),
    toBeGreaterThan: (n) => pollRun((v) => (v as unknown as ValueAssertions).toBeGreaterThan(n)),
    toBeGreaterThanOrEqual: (n) => pollRun((v) => (v as unknown as ValueAssertions).toBeGreaterThanOrEqual(n)),
    toBeLessThan: (n) => pollRun((v) => (v as unknown as ValueAssertions).toBeLessThan(n)),
    toBeLessThanOrEqual: (n) => pollRun((v) => (v as unknown as ValueAssertions).toBeLessThanOrEqual(n)),
    toBeCloseTo: (expected, numDigits) => pollRun((v) => (v as unknown as ValueAssertions).toBeCloseTo(expected, numDigits)),
    toHaveLength: (len) => pollRun((v) => (v as unknown as ValueAssertions).toHaveLength(len)),
    toHaveProperty: (...args) => pollRun((v) => (v as unknown as ValueAssertions).toHaveProperty(...args)),
    toMatchObject: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toMatchObject(expected)),
    toContainEqual: (expected) => pollRun((v) => (v as unknown as ValueAssertions).toContainEqual(expected)),
  };

  const out = assertions as unknown as Record<string, unknown>;
  for (const name of Object.keys(customMatchers)) {
    if (name === 'not' || typeof customMatchers[name] !== 'function') continue;
    out[name] = (...args: unknown[]) =>
      pollRun((v) => (v[name] as (...a: unknown[]) => unknown)(...args));
  }

  return assertions;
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
  const describe = locator ? () => locator.describe() : undefined;
  return new Proxy(target, {
    get(t, prop, receiver) {
      const value = Reflect.get(t, prop, receiver);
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
      err.message = `${text}\n\n${err.message}`;
    }
    return err;
  };
  return new Proxy(target, {
    get(t, prop, receiver) {
      const value = Reflect.get(t, prop, receiver);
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

function expectImpl(
  actual: unknown,
  soft = false,
  message?: unknown,
  customMatchers: CustomMatchers = {}
): LocatorAssertions | PageAssertions | ValueAssertions {
  if (isLocatorLike(actual)) {
    return withMessage(
      trackAssertions(makeLocatorAssertions(actual, false, soft, customMatchers), 'expect', actual),
      message
    );
  }
  if (isPageBrand(actual)) {
    return withMessage(
      trackAssertions(makePageAssertions(actual as PageImpl, false, soft, customMatchers), 'expect'),
      message
    );
  }
  return withMessage(
    trackAssertions(makeValueAssertions(actual, false, soft, false, customMatchers), 'expect'),
    message
  );
}

function createExpect<M extends CustomMatchers>(customMatchers: M): ExpectFn<M> {
  const softFn = Object.assign(
    (actual: unknown, message?: unknown) => expectImpl(actual, true, message, customMatchers),
    {
      poll: <T>(
        fn: () => T | Promise<T>,
        options?: { timeout?: number; intervals?: number[]; message?: string }
      ) => trackAssertions(makePollAssertions(fn, false, options, true, customMatchers), 'expect.poll'),
    }
  ) as ExpectFn<M>['soft'];

  const fn = Object.assign(
    ((actual: unknown, message?: unknown) =>
      expectImpl(actual, false, message, customMatchers)) as ExpectFn<M>,
    {
      soft: softFn,
      poll: <T>(
        fn: () => T | Promise<T>,
        options?: { timeout?: number; intervals?: number[]; message?: string }
      ) => trackAssertions(makePollAssertions(fn, false, options, false, customMatchers), 'expect.poll'),
      extend: <Added extends CustomMatchers>(matchers: Added & ThisType<ExpectMatcherState>) =>
        createExpect({ ...customMatchers, ...matchers } as Omit<M, keyof Added> & Added),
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
