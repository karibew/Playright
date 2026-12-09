import assert from 'node:assert/strict';
import path from 'node:path';
import { abortableDelay, isTestAbortedError, PlayRightRpcError } from './ipc.ts';
import { parseAriaTemplate, unshiftAriaTemplate } from './ariaTemplate.ts';
import { isLocatorLike, LocatorImpl, toStringMatcher } from './locator.ts';
import { isPageLike, PageImpl } from './page.ts';
import type {
  Locator,
  Page,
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
  defaultVisualOpts?: {
    threshold?: number;
    maxDiffPixels?: number;
    maxDiffPixelRatio?: number;
  };
  lastFailedLocator?: string;
  lastExpected?: string;
  lastActual?: string;
  lastDiffPaths?: { expected: string; actual: string; diff?: string };
  lastNearMatches?: Array<{ ref_id: number; role: string; name: string }>;
  softErrors?: Error[];
  screenshotSeq?: number;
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
function recursiveEquals(a: unknown, b: unknown, seen = new Map<object, object>()): boolean {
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
    return a.every((item, i) => recursiveEquals(item, b[i], seen));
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
  const defined = (o: object) =>
    Object.keys(o).filter((k) => (o as Record<string, unknown>)[k] !== undefined);
  const ka = defined(a);
  const kb = new Set(defined(b));
  if (ka.length !== kb.size) return false;
  return ka.every(
    (k) =>
      kb.has(k) &&
      recursiveEquals((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k], seen)
  );
}

/** Subset match used by `toMatchObject`: every expected key must be present and match. */
function matchesObjectSubset(actual: unknown, expected: unknown): boolean {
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
  try {
    return JSON.stringify(v) ?? String(v);
  } catch {
    return String(v);
  }
}

/** The `assert_locator` payload for `toMatchAriaSnapshot`, or a Playwright-worded error. */
function ariaSnapshotAssertion(expected: unknown): unknown {
  if (typeof expected !== 'string') {
    throw new Error(
      'toMatchAriaSnapshot() needs an inline template string: snapshot files (.aria.yml) are not supported yet'
    );
  }
  const source = unshiftAriaTemplate(expected);
  return { assert: 'to_match_aria_snapshot', template: parseAriaTemplate(source), expected: source };
}

export interface LocatorAssertions {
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
  toHaveCount(count: number, options?: TimeoutOption): Promise<void>;
  /**
   * Matches the element's accessibility tree against a YAML template, partially as in
   * Playwright: unlisted nodes, names and attributes are ignored. Inline templates only.
   */
  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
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
}

export interface PageAssertions {
  readonly not: PageAssertions;
  toHaveURL(
    urlOrRegExp: string | RegExp | ((url: URL) => boolean),
    options?: TimeoutOption
  ): Promise<void>;
  toHaveTitle(titleOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  /** `toMatchAriaSnapshot` on the page's `<body>`. */
  toMatchAriaSnapshot(expected: string, options?: TimeoutOption): Promise<void>;
  toMatchScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
  toHaveScreenshot(
    nameOrOptions?: string | VisualDiffOptions,
    options?: VisualDiffOptions
  ): Promise<void>;
}

export interface ValueAssertions {
  readonly not: ValueAssertions;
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
  toBeGreaterThan(n: number): void;
  toBeGreaterThanOrEqual(n: number): void;
  toBeLessThan(n: number): void;
  toBeLessThanOrEqual(n: number): void;
  toHaveLength(len: number): void;
  /** Passes when every property of `expected` is found, recursively, in the actual value. */
  toMatchObject(expected: Record<string, unknown> | unknown[]): void;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  toThrow(expected?: string | RegExp | Error | (new (...args: any[]) => unknown)): void;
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
  toBeGreaterThan(n: number): Promise<void>;
  toBeGreaterThanOrEqual(n: number): Promise<void>;
  toBeLessThan(n: number): Promise<void>;
  toBeLessThanOrEqual(n: number): Promise<void>;
  toHaveLength(len: number): Promise<void>;
  toMatchObject(expected: Record<string, unknown> | unknown[]): Promise<void>;
}

function makeLocatorAssertions(
  loc: LocatorImpl,
  negate: boolean,
  soft = false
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
      new Error(`expect(locator).${negate ? 'not.' : ''}${label} failed after ${budget}ms`),
      soft
    );
  };

  return {
    get not() {
      return makeLocatorAssertions(loc, !negate, soft);
    },
    toBeInViewport: (opts) => {
      const ratio = opts?.ratio;
      return runPolled<number>(
        'toBeInViewport()',
        ratio === undefined ? 'viewport ratio > 0' : `viewport ratio >= ${ratio}`,
        () => loc.evaluate<number>(VIEWPORT_RATIO_FN, undefined, { timeout: 0 }),
        (seen) => (ratio === undefined || ratio === 0 ? seen > 0 : seen >= ratio - 1e-9),
        opts?.timeout
      );
    },
    toHaveCSS: (name, value, opts) =>
      runPolled<string>(
        `toHaveCSS(${JSON.stringify(name)})`,
        fmtValue(value),
        () =>
          loc.evaluate<string, string>(
            '(el, prop) => getComputedStyle(el).getPropertyValue(prop)',
            name,
            { timeout: 0 }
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
    toHaveCount: (count, opts) =>
      runAssert({ assert: 'to_have_count', count }, opts?.timeout),
    toMatchAriaSnapshot: async (expected, opts) => {
      let assertion: unknown;
      try {
        assertion = ariaSnapshotAssertion(expected);
      } catch (err) {
        if (!soft) clearTransientErrorMeta(getActiveExpectContext());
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
  };
}

function makePageAssertions(
  page: PageImpl,
  negate: boolean,
  soft = false
): PageAssertions {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;

  const runAssert = async (assertion: unknown, timeout?: number) => {
    if (!soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      await page.client.send(page.sessionId, 'assert_page', {
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout,
      });
    } catch (err) {
      if (isTestAbortedError(err)) throw err;
      try {
        recordErrorMeta(err, 'page');
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };

  return {
    get not() {
      return makePageAssertions(page, !negate, soft);
    },
    toMatchAriaSnapshot: (expected, opts) =>
      makeLocatorAssertions(page.locator('body') as unknown as LocatorImpl, negate, soft).toMatchAriaSnapshot(expected, opts),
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
            if (ok !== negate) return;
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
      return runAssert(
        { assert: 'to_have_url', expected: toStringMatcher(resolved, true) },
        opts?.timeout
      );
    },
    toHaveTitle: (titleOrRegExp, opts) =>
      runAssert(
        {
          assert: 'to_have_title',
          expected: toStringMatcher(titleOrRegExp, true),
        },
        opts?.timeout
      ),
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
  };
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
  const baselinePath = path.join(
    specDir,
    snapshotDir,
    specBase,
    `${engine}-${safeName}.webp`
  );
  const artifactDir =
    ctx?.testInfo.outputDir ?? path.join(process.cwd(), 'test-results', safeName);
  const maskChains = (opts?.mask ?? [])
    .filter((m): m is LocatorImpl => isLocatorLike(m))
    .map((m) => m.chain);

  try {
    await client.send(sessionId, 'match_screenshot', {
      locator: locator?.chain,
      baseline_path: baselinePath,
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
  inPoll = false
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

  return {
    get not() {
      return makeValueAssertions(actual, !negate, soft, inPoll);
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
      check(has, `Expected ${JSON.stringify(actual)} to contain ${JSON.stringify(expected)}`);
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
      check(Boolean(actual), `Expected ${JSON.stringify(actual)} to be truthy`);
    },
    toBeFalsy() {
      check(!actual, `Expected ${JSON.stringify(actual)} to be falsy`);
    },
    toBeNull() {
      check(actual === null, `Expected ${JSON.stringify(actual)} to be null`);
    },
    toBeUndefined() {
      check(actual === undefined, `Expected ${JSON.stringify(actual)} to be undefined`);
    },
    toBeDefined() {
      check(actual !== undefined, 'Expected value to be defined');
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
    toHaveLength(len) {
      const actualLen = (actual as { length?: number })?.length;
      check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
    },
    toThrow(expected) {
      if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
      if (typeof actual !== 'function') {
        handleSoftOrThrow(new Error('expect(fn).toThrow() requires a function'), soft);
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
          new Error(`Expected function not to throw matching ${expected ?? 'any'}, but threw ${String(threw)}`),
          soft
        );
      }
    },
  };
}

export interface ExpectFn {
  (actual: Locator, message?: ExpectMessage): LocatorAssertions;
  (actual: Page, message?: ExpectMessage): PageAssertions;
  (actual: unknown, message?: ExpectMessage): ValueAssertions;
  soft: {
    (actual: Locator, message?: ExpectMessage): LocatorAssertions;
    (actual: Page, message?: ExpectMessage): PageAssertions;
    (actual: unknown, message?: ExpectMessage): ValueAssertions;
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => PollValueAssertions;
  };
  poll: <T>(
    fn: () => T | Promise<T>,
    options?: { timeout?: number; intervals?: number[]; message?: string }
  ) => PollValueAssertions;
}

/** Custom failure message, as `expect(value, 'message')` or `expect(value, { message })`. */
export type ExpectMessage = string | { message?: string };

function makePollAssertions<T>(
  fn: () => T | Promise<T>,
  negate: boolean,
  options?: { timeout?: number; intervals?: number[]; message?: string },
  soft = false
): PollValueAssertions {
  const pollRun = async (op: (v: ValueAssertions) => void): Promise<void> => {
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
    while (true) {
      try {
        const val = await fn();
        lastVal = val;
        const assertions = makeValueAssertions(val, negate, false, true);
        op(assertions);
        return;
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        lastErr = err;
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

  return {
    get not() {
      return makePollAssertions(fn, !negate, options, soft);
    },
    toBe: (expected) => pollRun((v) => v.toBe(expected)),
    toEqual: (expected) => pollRun((v) => v.toEqual(expected)),
    toStrictEqual: (expected) => pollRun((v) => v.toStrictEqual(expected)),
    toContain: (expected) => pollRun((v) => v.toContain(expected)),
    toMatch: (expected) => pollRun((v) => v.toMatch(expected)),
    toBeTruthy: () => pollRun((v) => v.toBeTruthy()),
    toBeFalsy: () => pollRun((v) => v.toBeFalsy()),
    toBeNull: () => pollRun((v) => v.toBeNull()),
    toBeUndefined: () => pollRun((v) => v.toBeUndefined()),
    toBeDefined: () => pollRun((v) => v.toBeDefined()),
    toBeGreaterThan: (n) => pollRun((v) => v.toBeGreaterThan(n)),
    toBeGreaterThanOrEqual: (n) => pollRun((v) => v.toBeGreaterThanOrEqual(n)),
    toBeLessThan: (n) => pollRun((v) => v.toBeLessThan(n)),
    toBeLessThanOrEqual: (n) => pollRun((v) => v.toBeLessThanOrEqual(n)),
    toHaveLength: (len) => pollRun((v) => v.toHaveLength(len)),
    toMatchObject: (expected) => pollRun((v) => v.toMatchObject(expected)),
  };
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
  message?: unknown
): LocatorAssertions | PageAssertions | ValueAssertions {
  if (isLocatorLike(actual)) {
    return withMessage(makeLocatorAssertions(actual, false, soft), message);
  }
  if (isPageLike(actual)) {
    return withMessage(makePageAssertions(actual, false, soft), message);
  }
  return withMessage(makeValueAssertions(actual, false, soft), message);
}

const softExpect = Object.assign(
  (actual: unknown, message?: unknown) => expectImpl(actual, true, message),
  {
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => makePollAssertions(fn, false, options, true),
  }
) as ExpectFn['soft'];

export const expect: ExpectFn = Object.assign(
  ((actual: unknown, message?: unknown) => expectImpl(actual, false, message)) as ExpectFn,
  {
    soft: softExpect,
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => makePollAssertions(fn, false, options),
  }
);
