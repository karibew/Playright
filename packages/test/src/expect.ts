import assert from 'node:assert/strict';
import path from 'node:path';
import { PlayRightRpcError } from './ipc.ts';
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
  if (soft && ctx) {
    if (!ctx.softErrors) ctx.softErrors = [];
    ctx.softErrors.push(err instanceof Error ? err : new Error(String(err)));
    return;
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
  toHaveURL(urlOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveTitle(titleOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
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
      try {
        recordErrorMeta(err, loc.describe());
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };

  return {
    get not() {
      return makeLocatorAssertions(loc, !negate, soft);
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

  return {
    get not() {
      return makeValueAssertions(actual, !negate, soft, inPoll);
    },
    toBe(expected) {
      if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.strictEqual(actual, expected);
        } else {
          assert.notStrictEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    },
    toEqual(expected) {
      if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.deepEqual(actual, expected);
        } else {
          assert.notDeepEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    },
    toStrictEqual(expected) {
      if (!soft && !inPoll) clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.deepStrictEqual(actual, expected);
        } else {
          assert.notDeepStrictEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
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
  (actual: Locator): LocatorAssertions;
  (actual: Page): PageAssertions;
  (actual: unknown): ValueAssertions;
  soft: {
    (actual: Locator): LocatorAssertions;
    (actual: Page): PageAssertions;
    (actual: unknown): ValueAssertions;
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
      await new Promise((r) => setTimeout(r, Math.min(waitMs, Math.max(1, deadline - Date.now()))));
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
  };
}

function expectImpl(
  actual: unknown,
  soft = false
): LocatorAssertions | PageAssertions | ValueAssertions {
  if (isLocatorLike(actual)) {
    return makeLocatorAssertions(actual, false, soft);
  }
  if (isPageLike(actual)) {
    return makePageAssertions(actual, false, soft);
  }
  return makeValueAssertions(actual, false, soft);
}

const softExpect = Object.assign(
  (actual: unknown) => expectImpl(actual, true),
  {
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => makePollAssertions(fn, false, options, true),
  }
) as ExpectFn['soft'];

export const expect: ExpectFn = Object.assign(
  ((actual: unknown) => expectImpl(actual, false)) as ExpectFn,
  {
    soft: softExpect,
    poll: <T>(
      fn: () => T | Promise<T>,
      options?: { timeout?: number; intervals?: number[]; message?: string }
    ) => makePollAssertions(fn, false, options),
  }
);
