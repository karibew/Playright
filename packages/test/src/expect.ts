import assert from 'node:assert/strict';
import path from 'node:path';
import { PlayRightRpcError } from './ipc.ts';
import { LocatorImpl, toStringMatcher } from './locator.ts';
import { PageImpl } from './page.ts';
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
}

export function setActiveExpectContext(ctx: ActiveExpectContext | null): void {
  (globalThis as Record<string, unknown>).__playrightExpectContext = ctx;
}

export function getActiveExpectContext(): ActiveExpectContext | null {
  return ((globalThis as Record<string, unknown>).__playrightExpectContext as ActiveExpectContext | null | undefined) ?? null;
}

function recordErrorMeta(err: unknown, locatorDesc?: string): never {
  const ctx = getActiveExpectContext();
  if (ctx) {
    if (locatorDesc) {
      ctx.lastFailedLocator = locatorDesc;
    }
    if (err instanceof PlayRightRpcError) {
      if (err.expected !== undefined) ctx.lastExpected = err.expected;
      if (err.actual !== undefined) ctx.lastActual = err.actual;
      if (err.nearMatches) ctx.lastNearMatches = err.nearMatches;
      if (err.code === 'VISUAL_DIFF_FAILED' && err.expected && err.actual) {
        ctx.lastDiffPaths = {
          expected: err.expected,
          actual: err.actual,
          diff: err.snapshotPath,
        };
      }
    }
  }
  throw err;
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
  toMatchScreenshot(name: string, options?: VisualDiffOptions): Promise<void>;
}

export interface PageAssertions {
  readonly not: PageAssertions;
  toHaveURL(urlOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveTitle(titleOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  toMatchScreenshot(name: string, options?: VisualDiffOptions): Promise<void>;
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
  toBeLessThan(n: number): void;
  toHaveLength(len: number): void;
  toThrow(expected?: string | RegExp): void;
}

function makeLocatorAssertions(loc: LocatorImpl, negate: boolean): LocatorAssertions {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;

  const runAssert = async (assertion: unknown, timeout?: number) => {
    try {
      await loc.client.send(loc.sessionId, 'assert_locator', {
        locator: loc.chain,
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout,
      });
    } catch (err) {
      recordErrorMeta(err, loc.describe());
    }
  };

  return {
    get not() {
      return makeLocatorAssertions(loc, !negate);
    },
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
      const arr = Array.isArray(expected) ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, true)
      );
      return runAssert(
        {
          assert: 'to_have_text',
          expected: matchers,
          use_inner_text: !!opts?.useInnerText,
          ignore_case: !!opts?.ignoreCase,
        },
        opts?.timeout
      );
    },
    toContainText: (expected, opts) => {
      const arr = Array.isArray(expected) ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, false)
      );
      return runAssert(
        {
          assert: 'to_contain_text',
          expected: matchers,
          ignore_case: !!opts?.ignoreCase,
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
      const arr = Array.isArray(expected) ? expected : [expected];
      const matchers: StringMatcherPayload[] = arr.map((x) =>
        toStringMatcher(x, true)
      );
      return runAssert(
        { assert: 'to_have_class', expected: matchers },
        opts?.timeout
      );
    },
    toHaveCount: (count, opts) =>
      runAssert({ assert: 'to_have_count', count }, opts?.timeout),
    toMatchScreenshot: (name, opts) =>
      runMatchScreenshot(loc.client, loc.sessionId, loc, name, opts),
  };
}

function makePageAssertions(page: PageImpl, negate: boolean): PageAssertions {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;

  const runAssert = async (assertion: unknown, timeout?: number) => {
    try {
      await page.client.send(page.sessionId, 'assert_page', {
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout,
      });
    } catch (err) {
      recordErrorMeta(err, 'page');
    }
  };

  return {
    get not() {
      return makePageAssertions(page, !negate);
    },
    toHaveURL: (urlOrRegExp, opts) => {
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
    toMatchScreenshot: (name, opts) =>
      runMatchScreenshot(page.client, page.sessionId, undefined, name, opts),
  };
}

async function runMatchScreenshot(
  client: PageImpl['client'],
  sessionId: string,
  locator: LocatorImpl | undefined,
  name: string,
  opts?: VisualDiffOptions
): Promise<void> {
  const ctx = getActiveExpectContext();
  const specFile = ctx?.testInfo.file ?? 'default.spec.ts';
  const specDir = path.dirname(specFile);
  const specBase = path.basename(specFile);
  const engine = ctx?.engine ?? 'chromium';
  const snapshotDir = ctx?.snapshotDir ?? '__screenshots__';
  const safeName = name.replace(/[^a-zA-Z0-9._-]+/g, '-').replace(/\.webp$/i, '');
  const baselinePath = path.join(
    specDir,
    snapshotDir,
    specBase,
    `${engine}-${safeName}.webp`
  );
  const artifactDir = ctx?.testInfo.outputDir ?? path.join(process.cwd(), 'test-results', safeName);
  const maskChains = (opts?.mask ?? [])
    .filter((m): m is LocatorImpl => m instanceof LocatorImpl)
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
    });
  } catch (err) {
    recordErrorMeta(err, locator ? locator.describe() : 'page.toMatchScreenshot');
  }
}

function makeValueAssertions(actual: unknown, negate: boolean): ValueAssertions {
  const check = (cond: boolean, message: string) => {
    const ok = negate ? !cond : cond;
    if (!ok) {
      const ctx = getActiveExpectContext();
      if (ctx) {
        ctx.lastActual = JSON.stringify(actual);
      }
      throw new Error(negate ? `Expected NOT: ${message}` : message);
    }
  };

  return {
    get not() {
      return makeValueAssertions(actual, !negate);
    },
    toBe(expected) {
      if (!negate) {
        assert.strictEqual(actual, expected);
      } else {
        assert.notStrictEqual(actual, expected);
      }
    },
    toEqual(expected) {
      if (!negate) {
        assert.deepEqual(actual, expected);
      } else {
        assert.notDeepEqual(actual, expected);
      }
    },
    toStrictEqual(expected) {
      if (!negate) {
        assert.deepStrictEqual(actual, expected);
      } else {
        assert.notDeepStrictEqual(actual, expected);
      }
    },
    toContain(expected) {
      const has =
        typeof actual === 'string'
          ? actual.includes(String(expected))
          : Array.isArray(actual)
            ? actual.includes(expected)
            : false;
      check(has, `Expected ${JSON.stringify(actual)} to contain ${JSON.stringify(expected)}`);
    },
    toMatch(expected) {
      const str = String(actual);
      const ok =
        expected instanceof RegExp
          ? expected.test(str)
          : str.includes(expected);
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
    toBeLessThan(n) {
      check(Number(actual) < n, `Expected ${actual} < ${n}`);
    },
    toHaveLength(len) {
      const actualLen = (actual as { length?: number })?.length;
      check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
    },
    toThrow(expected) {
      if (typeof actual !== 'function') {
        throw new Error('expect(fn).toThrow() requires a function');
      }
      let threw: unknown = undefined;
      let didThrow = false;
      try {
        (actual as () => unknown)();
      } catch (e) {
        didThrow = true;
        threw = e;
      }
      if (!negate && !didThrow) {
        throw new Error('Expected function to throw, but it did not');
      }
      if (negate && didThrow) {
        throw new Error(`Expected function not to throw, but threw ${String(threw)}`);
      }
      if (!negate && expected !== undefined) {
        const msg = threw instanceof Error ? threw.message : String(threw);
        const ok =
          expected instanceof RegExp ? expected.test(msg) : msg.includes(expected);
        if (!ok) {
          throw new Error(`Expected thrown error ${JSON.stringify(msg)} to match ${String(expected)}`);
        }
      }
    },
  };
}

export function expect(actual: Locator): LocatorAssertions;
export function expect(actual: Page): PageAssertions;
export function expect(actual: unknown): ValueAssertions;
export function expect(
  actual: unknown
): LocatorAssertions | PageAssertions | ValueAssertions {
  if (actual instanceof LocatorImpl) {
    return makeLocatorAssertions(actual, false);
  }
  if (actual instanceof PageImpl) {
    return makePageAssertions(actual, false);
  }
  return makeValueAssertions(actual, false);
}
