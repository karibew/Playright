import type {
  BuiltinFixtures,
  PlayRightUseOptions,
  TestAnnotation,
  TestDetails,
  TestInfo,
  WorkerInfo,
} from './types.ts';

export type { TestAnnotation, TestDetails };

export type FixtureDef<Fixtures, V> = (
  fixtures: Fixtures,
  use: (value: V) => Promise<void>,
  testInfo: TestInfo
) => Promise<void> | void;

export interface FixtureOptions {
  /** Run for every test, whether or not the test asks for it. */
  auto?: boolean;
  /** Declares a plain value that `test.use({ name: value })` can override. */
  option?: boolean;
  /** Fixture lifetime: `'test'` (default, per test) or `'worker'` (cached per worker). */
  scope?: 'test' | 'worker';
  timeout?: number;
}

export type FixtureDefinitions<Base, Custom> = {
  [K in keyof Custom]:
    | FixtureDef<Base & Custom, Custom[K]>
    | [FixtureDef<Base & Custom, Custom[K]>, FixtureOptions]
    | [Custom[K], FixtureOptions & { option: true }];
} & {
  // A built-in fixture (`page`, `context`…) can be overridden; the override receives the
  // original.
  [K in keyof Base]?:
    | FixtureDef<Base & Custom, Base[K]>
    | [FixtureDef<Base & Custom, Base[K]>, FixtureOptions];
};

export interface TestScopeHooks {
  id: number;
  beforeAllHooks: Array<(fixtures: Record<string, unknown>, workerInfo: WorkerInfo) => Promise<void> | void>;
  afterAllHooks: Array<(fixtures: Record<string, unknown>, workerInfo: WorkerInfo) => Promise<void> | void>;
}

/** A registered fixture: either a setup function or an overridable option value. */
export interface RegisteredFixture {
  id: number;
  fn?: FixtureDef<Record<string, unknown>, unknown>;
  optionDefault?: unknown;
  isOption: boolean;
  auto: boolean;
  scope: 'test' | 'worker';
  /** Fixture names the setup function destructures; `null` = unknown, give it everything. */
  deps: string[] | null;
  /** The definition this one overrides (an earlier `extend` of the same name), if any. */
  parent?: RegisteredFixture;
  /** Original fixture object when cloned during `mergeTests`, for diamond deduplication. */
  origin?: RegisteredFixture;
}

let nextFixtureId = 1;

/**
 * Names destructured by the first parameter of a test / hook / fixture function:
 * `async ({ page, user }) => …` → `['page', 'user']`. Returns `[]` when the function takes
 * no fixtures and `null` when the parameter is not a plain destructuring pattern (then every
 * fixture must be provided).
 */
export function fixtureParamNames(fn: unknown): string[] | null {
  if (typeof fn !== 'function') return [];
  const src = Function.prototype.toString.call(fn);
  const head = src.match(/^\s*(?:async\s*)?(?:function\s*\*?\s*[\w$]*|[\w$]+)?\s*\(/);
  if (!head) {
    // `x => …` / `async x => …`: a single bare parameter that receives the whole fixture bag.
    return /^\s*(?:async\s+)?[\w$]+\s*=>/.test(src) ? null : [];
  }
  let i = head[0].length;
  while (i < src.length && /\s/.test(src[i])) i++;
  if (src[i] === ')') return [];
  if (src[i] !== '{') return null;
  // Scan the balanced `{ … }` pattern, splitting on top-level commas.
  const names: string[] = [];
  let depth = 0;
  let token = '';
  const flush = () => {
    const part = token.trim();
    token = '';
    if (!part) return true;
    if (part.startsWith('...')) return false;
    const key = part.split(/[:=]/)[0].trim().replace(/^['"]|['"]$/g, '');
    // Anything that is not a plain property name means the pattern was not understood:
    // the caller then falls back to setting up every fixture.
    if (!/^[A-Za-z_$][\w$]*$/.test(key)) return false;
    names.push(key);
    return true;
  };
  for (; i < src.length; i++) {
    const ch = src[i];
    if (ch === '/' && src[i + 1] === '/') {
      const eol = src.indexOf('\n', i);
      i = eol < 0 ? src.length : eol;
      continue;
    }
    if (ch === '/' && src[i + 1] === '*') {
      const end = src.indexOf('*/', i + 2);
      if (end < 0) return null;
      i = end + 1;
      continue;
    }
    if (ch === '{' || ch === '[' || ch === '(') {
      depth++;
      if (depth === 1) continue;
    } else if (ch === '}' || ch === ']' || ch === ')') {
      depth--;
      if (depth === 0) {
        return flush() ? names : null;
      }
    } else if (ch === ',' && depth === 1) {
      if (!flush()) return null;
      continue;
    }
    if (depth >= 1) token += ch;
  }
  return null;
}

export interface SkipCondition {
  fn: (fixtures: Record<string, unknown>) => boolean;
  reason?: string;
  fixme?: boolean;
}

export interface RegisteredTest {
  id: number;
  title: string;
  titlePath: string[];
  file: string;
  line: number;
  skip: boolean;
  skipReason?: string;
  only: boolean;
  fixme: boolean;
  expectedFail?: boolean;
  timeoutMs?: number;
  /** `test.slow()` was declared on an enclosing scope: the timeout is tripled. */
  slow?: boolean;
  useOptions: PlayRightUseOptions;
  customFixtures: Record<string, RegisteredFixture>;
  beforeEachHooks: Array<(fixtures: Record<string, unknown>, info: TestInfo) => Promise<void> | void>;
  afterEachHooks: Array<(fixtures: Record<string, unknown>, info: TestInfo) => Promise<void> | void>;
  beforeAllHooks: Array<(fixtures: Record<string, unknown>, workerInfo: WorkerInfo) => Promise<void> | void>;
  afterAllHooks: Array<(fixtures: Record<string, unknown>, workerInfo: WorkerInfo) => Promise<void> | void>;
  skipConditions?: SkipCondition[];
  failConditions?: SkipCondition[];
  scopes: TestScopeHooks[];
  fn: (fixtures: Record<string, unknown>, testInfo: TestInfo) => Promise<void> | void;
  /** Innermost `describe.configure({ mode: 'serial' })` scope: a failure skips the rest. */
  serialScopeId?: number;
  /** Effective execution mode from enclosing `describe.parallel` / `describe.serial` / `describe.configure({ mode })`. */
  mode?: 'default' | 'parallel' | 'serial';
  /** Scope ID that groups this test when it is not parallel. */
  modeScopeId?: number;
  /** `describe.configure({ retries })` of the nearest scope that sets it. */
  retries?: number;
  tags: string[];
  annotations: TestAnnotation[];
}


interface DescribeScope {
  scopeId: number;
  titlePath: string[];
  useOptions: PlayRightUseOptions;
  beforeEachHooks: RegisteredTest['beforeEachHooks'];
  afterEachHooks: RegisteredTest['afterEachHooks'];
  beforeAllHooks: RegisteredTest['beforeAllHooks'];
  afterAllHooks: RegisteredTest['afterAllHooks'];
  skipConditions?: SkipCondition[];
  failConditions?: SkipCondition[];
  slow?: boolean;
  skip?: boolean;
  only?: boolean;
  fixme?: boolean;
  expectedFail?: boolean;
  timeoutMs?: number;
  serial?: boolean;
  mode?: 'default' | 'parallel' | 'serial';
  retries?: number;
  tags?: string[];
  annotations?: TestAnnotation[];
}

export interface SuiteRegistry {
  currentFile: string;
  nextId: number;
  nextScopeId: number;
  hasOnly: boolean;
  tests: RegisteredTest[];
  scopeStack: DescribeScope[];
}

export function resetRegistry(file: string): SuiteRegistry {
  const reg: SuiteRegistry = {
    currentFile: file,
    nextId: 1,
    nextScopeId: 2,
    hasOnly: false,
    tests: [],
    scopeStack: [
      {
        scopeId: 1,
        titlePath: [],
        useOptions: {},
        beforeEachHooks: [],
        afterEachHooks: [],
        beforeAllHooks: [],
        afterAllHooks: [],
      },
    ],
  };
  (globalThis as Record<string, unknown>).__playrightRegistry = reg;
  return reg;
}

function getRegistry(): SuiteRegistry {
  const g = globalThis as Record<string, unknown>;
  if (!g.__playrightRegistry) {
    return resetRegistry('unknown.spec.ts');
  }
  return g.__playrightRegistry as SuiteRegistry;
}

function topScope(): DescribeScope {
  const reg = getRegistry();
  return reg.scopeStack[reg.scopeStack.length - 1];
}

function mergedUseOptions(): PlayRightUseOptions {
  const reg = getRegistry();
  let merged: PlayRightUseOptions = {};
  for (const s of reg.scopeStack) {
    merged = { ...merged, ...s.useOptions };
  }
  return merged;
}

function mergedSlow(): boolean {
  return getRegistry().scopeStack.some((s) => s.slow === true);
}

function mergedTimeoutMs(): number | undefined {
  const reg = getRegistry();
  let timeoutMs: number | undefined;
  for (const s of reg.scopeStack) {
    if (s.timeoutMs !== undefined) {
      timeoutMs = s.timeoutMs;
    }
  }
  return timeoutMs;
}

function isInternalFrame(rawLine: string): boolean {
  const norm = rawLine.replace(/\\/g, '/');
  return (
    norm.includes('node:internal') ||
    norm.includes('/node_modules/') ||
    norm.includes('/@crewkit/playright/') ||
    norm.includes('/@playright/test/') ||
    norm.includes('/packages/test/src/') ||
    norm.includes('/packages/test/dist/') ||
    norm.includes('/sdk/test/src/') ||
    norm.includes('/sdk/test/dist/')
  );
}

function callerLine(): number {
  const stack = new Error().stack ?? '';
  const lines = stack.split('\n');
  const currentFileNorm = getRegistry().currentFile.replace(/\\/g, '/');
  for (let i = 1; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line) continue;
    const norm = line.replace(/\\/g, '/');
    if (norm.includes(currentFileNorm)) {
      const m = line.match(/:(\d+)(?::\d+)?\)?$/);
      if (m) return parseInt(m[1], 10);
    }
  }
  for (let i = 1; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line || isInternalFrame(line)) {
      continue;
    }
    const m = line.match(/:(\d+)(?::\d+)?\)?$/);
    if (m) return parseInt(m[1], 10);
  }
  return 1;
}

export interface DescribeFn {
  (title: string, fn: () => void): void;
  (title: string, details: TestDetails, fn: () => void): void;
  (fn: () => void): void;
  skip(title: string, fn: () => void): void;
  only(title: string, fn: () => void): void;
  fixme(title: string, fn: () => void): void;
  /** Tests of the group run in order; after a failure the rest of the group is skipped. */
  serial: DescribeFn;
  /** Tests of the group may run in parallel across workers. */
  parallel: DescribeFn;
  configure(options: { mode?: 'default' | 'parallel' | 'serial'; retries?: number; timeout?: number }): void;
}

export interface TestType<Fixtures = BuiltinFixtures> {
  (
    title: string,
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  (
    title: string,
    details: TestDetails,
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  describe: DescribeFn;
  beforeAll(
    fn: (fixtures: Omit<Fixtures, 'page' | 'context'>, workerInfo: WorkerInfo) => Promise<void> | void
  ): void;
  afterAll(
    fn: (fixtures: Omit<Fixtures, 'page' | 'context'>, workerInfo: WorkerInfo) => Promise<void> | void
  ): void;
  beforeEach(
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  afterEach(
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  skip: TestType<Fixtures> &
    ((condition?: boolean | ((fixtures: Fixtures) => boolean), reason?: string) => void);
  only: TestType<Fixtures>;
  fixme: TestType<Fixtures> &
    ((condition?: boolean | ((fixtures: Fixtures) => boolean), reason?: string) => void);
  fail: TestType<Fixtures> &
    ((condition?: boolean | ((fixtures: Fixtures) => boolean), reason?: string) => void);
  step<T>(title: string, body: () => Promise<T>): Promise<T>;
  /** Built-in options plus the option fixtures declared with `extend`; unknown keys are rejected. */
  use(options: PlayRightUseOptions & Partial<Omit<Fixtures, keyof BuiltinFixtures>>): void;
  setTimeout(timeout: number): void;
  /** Triples the timeout of the running test (or, with a false condition, does nothing). */
  slow(condition?: boolean, description?: string): void;
  /** Information about the running test. */
  info(): TestInfo;
  /** Overrides of existing fixtures only: `base.extend({ page: async ({ page }, use) => … })`. */
  extend(fixtures: {
    [K in keyof Fixtures]?:
      | FixtureDef<Fixtures, Fixtures[K]>
      | [FixtureDef<Fixtures, Fixtures[K]>, FixtureOptions];
  }): TestType<Fixtures>;
  extend<Custom extends Record<string, unknown>>(
    fixtures: FixtureDefinitions<Fixtures, Custom>
  ): TestType<Fixtures & Custom>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  mergeTests<T extends readonly TestType<any>[]>(...tests: T): TestType<MergedTestFixtures<T>>;
}

/* eslint-disable @typescript-eslint/no-explicit-any */
export type TestFixturesOf<T> = T extends TestType<infer F> ? F : Record<never, never>;

type MergeTestFixturesInner<T extends readonly TestType<any>[]> =
  T extends readonly [infer Head, ...infer Tail extends readonly TestType<any>[]]
    ? Omit<TestFixturesOf<Head>, keyof MergeTestFixturesInner<Tail>> & MergeTestFixturesInner<Tail>
    : Record<never, never>;

export type MergedTestFixtures<T extends readonly TestType<any>[]> =
  T extends readonly [] ? BuiltinFixtures : MergeTestFixturesInner<T>;
/* eslint-enable @typescript-eslint/no-explicit-any */

const CUSTOM_FIXTURES = Symbol.for('playright.customFixtures');

function buildTestFn<Fixtures>(
  customFixtures: Record<string, RegisteredFixture>,
  mode: { skip?: boolean; only?: boolean; fixme?: boolean; fail?: boolean } = {}
): TestType<Fixtures> {
  const register = (
    titleOrCond: string | boolean | ((fixtures: Fixtures) => boolean) | undefined,
    fnOrReasonOrDetails?:
      | ((fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void)
      | string
      | TestDetails,
    maybeFn?: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ) => {
    let details: TestDetails | undefined;
    let fnOrReason = fnOrReasonOrDetails as
      | ((fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void)
      | string
      | undefined;
    if (
      typeof titleOrCond === 'string' &&
      fnOrReasonOrDetails &&
      typeof fnOrReasonOrDetails === 'object'
    ) {
      details = fnOrReasonOrDetails;
      fnOrReason = maybeFn;
    }
    const reg = getRegistry();
    const scope = topScope();
    if (typeof titleOrCond === 'function' && (mode.skip || mode.fixme || mode.fail)) {
      const label = mode.fail ? 'fail' : mode.fixme ? 'fixme' : 'skip';
      if ((globalThis as Record<string, unknown>).__playrightActiveTestInfo) {
        throw new Error(
          `test.${label}(callback) can only be called at file or describe scope, not inside a test body`
        );
      }
      const entry: SkipCondition = {
        fn: titleOrCond as unknown as (fixtures: Record<string, unknown>) => boolean,
        reason: typeof fnOrReason === 'string' ? fnOrReason : undefined,
        fixme: !!mode.fixme,
      };
      if (mode.fail) {
        if (!scope.failConditions) scope.failConditions = [];
        scope.failConditions.push(entry);
      } else {
        if (!scope.skipConditions) scope.skipConditions = [];
        scope.skipConditions.push(entry);
      }
      return;
    }
    if ((typeof titleOrCond === 'boolean' || titleOrCond === undefined) && (mode.skip || mode.fixme || mode.fail)) {
      if (mode.fail) {
        if (titleOrCond !== false) {
          const reason = typeof fnOrReason === 'string' ? fnOrReason : undefined;
          const activeInfo = (globalThis as Record<string, unknown>).__playrightActiveTestInfo as
            | { expectedStatus?: string; annotations?: TestAnnotation[] }
            | undefined;
          if (activeInfo) {
            (globalThis as Record<string, unknown>).__playrightActiveTestExpectedFail = { reason };
            activeInfo.expectedStatus = 'failed';
            activeInfo.annotations?.push({
              type: 'fail',
              ...(reason ? { description: reason } : {}),
            });
          } else {
            scope.expectedFail = true;
            if (reason) {
              if (!scope.annotations) scope.annotations = [];
              scope.annotations.push({ type: 'fail', description: reason });
            }
          }
        }
        return;
      }
      if (titleOrCond === true || titleOrCond === undefined) {
        const reason = typeof fnOrReason === 'string' ? fnOrReason : '';
        const activeInfo = (globalThis as Record<string, unknown>).__playrightActiveTestInfo;
        if (activeInfo) {
          // Dynamic skip inside a test body
          throw new Error(`__PR_SKIP__:${reason}`);
        }
        // Called inside a `test.describe(...)` body or file scope (#209):
        // mark the current scope as skipped so every test in it is skipped cleanly.
        if (mode.fixme) scope.fixme = true;
        else scope.skip = true;
        if (reason) {
          if (!scope.annotations) scope.annotations = [];
          scope.annotations.push({ type: mode.fixme ? 'fixme' : 'skip', description: reason });
        }
      }
      return;
    }
    if (typeof titleOrCond !== 'string' || typeof fnOrReason !== 'function') {
      throw new Error('test(title, fn) requires a test title string and a test body function');
    }

    const allBeforeEach = reg.scopeStack.flatMap((s) => s.beforeEachHooks);
    const allAfterEach = [...reg.scopeStack].reverse().flatMap((s) => s.afterEachHooks);
    const allBeforeAll = reg.scopeStack.flatMap((s) => s.beforeAllHooks);
    const allAfterAll = [...reg.scopeStack].reverse().flatMap((s) => s.afterAllHooks);
    const allSkipConditions = reg.scopeStack.flatMap((s) => s.skipConditions ?? []);
    const allFailConditions = reg.scopeStack.flatMap((s) => s.failConditions ?? []);
    const scopeSkip = reg.scopeStack.some((s) => !!s.skip || !!s.fixme);
    const scopeFixme = reg.scopeStack.some((s) => !!s.fixme);
    const scopeFail = reg.scopeStack.some((s) => !!s.expectedFail);
    const scopeOnly = reg.scopeStack.some((s) => !!s.only);
    const scopes: TestScopeHooks[] = reg.scopeStack.map((s) => ({
      id: s.scopeId,
      beforeAllHooks: s.beforeAllHooks,
      afterAllHooks: s.afterAllHooks,
    }));

    if (mode.only || scopeOnly) {
      reg.hasOnly = true;
    }
    const serialScope = reg.scopeStack.find((s) => s.serial);
    const modeScope = serialScope
      ? serialScope
      : [...reg.scopeStack].reverse().find((s) => s.mode !== undefined);
    reg.tests.push({
      id: reg.nextId++,
      title: titleOrCond,
      titlePath: [...scope.titlePath, titleOrCond],
      file: reg.currentFile,
      line: callerLine(),
      skip: !!mode.skip || !!mode.fixme || scopeSkip,
      only: !!mode.only || scopeOnly,
      fixme: !!mode.fixme || scopeFixme,
      expectedFail: !!mode.fail || scopeFail || undefined,
      timeoutMs: mergedTimeoutMs(),
      slow: mergedSlow(),
      useOptions: mergedUseOptions(),
      customFixtures,
      beforeEachHooks: allBeforeEach,
      afterEachHooks: allAfterEach,
      beforeAllHooks: allBeforeAll,
      afterAllHooks: allAfterAll,
      skipConditions: allSkipConditions.length > 0 ? allSkipConditions : undefined,
      failConditions: allFailConditions.length > 0 ? allFailConditions : undefined,
      scopes,
      fn: fnOrReason as RegisteredTest['fn'],
      // The outermost serial group: a failure inside skips the rest of all of it, as Playwright does.
      serialScopeId: serialScope?.scopeId,
      mode: serialScope ? 'serial' : modeScope?.mode,
      modeScopeId: modeScope?.scopeId ?? reg.scopeStack[0].scopeId,
      retries: [...reg.scopeStack].reverse().find((s) => s.retries !== undefined)?.retries,
      tags: [
        ...reg.scopeStack.flatMap((s) => s.tags ?? []),
        ...detailList(details?.tag),
        ...(titleOrCond.match(/@[\w-]+/g) ?? []),
      ],
      annotations: [
        ...reg.scopeStack.flatMap((s) => s.annotations ?? []),
        ...detailList(details?.annotation),
      ],
    });
  };

  const fnObj = register as unknown as TestType<Fixtures>;

  const pushDescribe = (
    title: string,
    body: () => void,
    dMode: { skip?: boolean; only?: boolean; fixme?: boolean; serial?: boolean; mode?: 'default' | 'parallel' | 'serial' },
    details?: TestDetails
  ) => {
    const reg = getRegistry();
    const parent = topScope();
    if (mode.only || dMode.only) {
      reg.hasOnly = true;
    }
    reg.scopeStack.push({
      scopeId: reg.nextScopeId++,
      titlePath: title ? [...parent.titlePath, title] : parent.titlePath,
      useOptions: {},
      beforeEachHooks: [],
      afterEachHooks: [],
      beforeAllHooks: [],
      afterAllHooks: [],
      skip: !!mode.skip || !!dMode.skip,
      only: !!mode.only || !!dMode.only,
      fixme: !!mode.fixme || !!dMode.fixme,
      expectedFail: !!mode.fail,
      serial: !!dMode.serial,
      mode: dMode.mode,
      tags: [...detailList(details?.tag), ...(title.match(/@[\w-]+/g) ?? [])],
      annotations: detailList(details?.annotation),
    });
    try {
      body();
    } finally {
      reg.scopeStack.pop();
    }
  };

  // `describe(title, body)`, `describe(title, details, body)` or an anonymous `describe(body)`.
  const describeWith =
    (dMode: { skip?: boolean; only?: boolean; fixme?: boolean; serial?: boolean; mode?: 'default' | 'parallel' | 'serial' }) =>
    (a: string | (() => void), b?: TestDetails | (() => void), c?: () => void) => {
      if (typeof a === 'function') return pushDescribe('', a, dMode);
      if (typeof b === 'function') return pushDescribe(a, b, dMode);
      return pushDescribe(a, c as () => void, dMode, b);
    };
  const describeFn = describeWith({}) as unknown as DescribeFn;
  describeFn.serial = describeWith({ serial: true, mode: 'serial' }) as unknown as DescribeFn;
  describeFn.parallel = describeWith({ mode: 'parallel' }) as unknown as DescribeFn;
  describeFn.configure = (options) => {
    const scope = topScope();
    if (options?.mode === 'serial') {
      scope.serial = true;
      scope.mode = 'serial';
    } else if (options?.mode === 'parallel') {
      scope.mode = 'parallel';
    } else if (options?.mode === 'default') {
      scope.mode = 'default';
    }
    if (options?.retries !== undefined) scope.retries = options.retries;
    if (options?.timeout !== undefined) scope.timeoutMs = options.timeout;
  };
  describeFn.skip = (title: string, body: () => void) =>
    pushDescribe(title, body, { skip: true });
  describeFn.only = (title: string, body: () => void) =>
    pushDescribe(title, body, { only: true });
  describeFn.fixme = (title: string, body: () => void) =>
    pushDescribe(title, body, { fixme: true });
  fnObj.describe = describeFn;

  fnObj.beforeAll = (fn) => {
    topScope().beforeAllHooks.push(fn as RegisteredTest['beforeAllHooks'][number]);
  };

  fnObj.afterAll = (fn) => {
    topScope().afterAllHooks.push(fn as RegisteredTest['afterAllHooks'][number]);
  };

  fnObj.beforeEach = (fn) => {
    topScope().beforeEachHooks.push(fn as RegisteredTest['beforeEachHooks'][number]);
  };

  fnObj.afterEach = (fn) => {
    topScope().afterEachHooks.push(fn as RegisteredTest['afterEachHooks'][number]);
  };

  fnObj.use = (options) => {
    const scope = topScope();
    scope.useOptions = { ...scope.useOptions, ...options };
  };

  fnObj.setTimeout = (ms: number) => {
    const setter = (globalThis as Record<string, unknown>).__playrightSetActiveTestTimeout as
      | ((timeout: number) => void)
      | undefined;
    if (setter) {
      setter(ms);
    } else {
      topScope().timeoutMs = ms;
    }
  };

  fnObj.slow = (condition?: boolean) => {
    if (condition === false) return;
    const g = globalThis as Record<string, unknown>;
    const info = g.__playrightActiveTestInfo as TestInfo | undefined;
    const setter = g.__playrightSetActiveTestTimeout as ((timeout: number) => void) | undefined;
    if (!info || !setter) {
      // Declared in a describe block or at file level: applies to every test of the scope.
      topScope().slow = true;
      return;
    }
    // Triples once, however many times it is called and whether or not an enclosing
    // `describe` already declared the test slow.
    const marked = info as TestInfo & { __slowApplied?: boolean };
    if (marked.__slowApplied) return;
    marked.__slowApplied = true;
    setter(info.timeout * 3);
  };

  fnObj.info = () => {
    const info = (globalThis as Record<string, unknown>).__playrightActiveTestInfo as
      | TestInfo
      | undefined;
    if (!info) throw new Error('test.info() can only be called while a test is running');
    return info;
  };

  fnObj.step = async <T>(_title: string, body: () => Promise<T>): Promise<T> => {
    return await body();
  };

  fnObj.extend = <Custom extends Record<string, unknown>>(
    fixtures: FixtureDefinitions<Fixtures, Custom>
  ): TestType<Fixtures & Custom> => {
    const added: Record<string, RegisteredFixture> = {};
    for (const [name, raw] of Object.entries(fixtures as Record<string, unknown>)) {
      const [value, opts] = Array.isArray(raw)
        ? (raw as [unknown, FixtureOptions | undefined])
        : [raw, undefined];
      const scope: 'test' | 'worker' = opts?.scope === 'worker' ? 'worker' : 'test';
      if (opts?.option || typeof value !== 'function') {
        added[name] = {
          id: nextFixtureId++,
          optionDefault: value,
          isOption: true,
          auto: false,
          scope,
          deps: [],
          parent: customFixtures[name],
        };
      } else {
        added[name] = {
          id: nextFixtureId++,
          fn: value as FixtureDef<Record<string, unknown>, unknown>,
          isOption: false,
          auto: !!opts?.auto,
          scope,
          deps: fixtureParamNames(value),
          // Overriding an earlier override chains to it: `{ page }` is what that one provides.
          parent: customFixtures[name],
        };
      }
    }
    return buildTestFn<Fixtures & Custom>({ ...customFixtures, ...added }, mode);
  };

  fnObj.mergeTests = mergeTests;

  Object.defineProperty(fnObj, CUSTOM_FIXTURES, {
    value: customFixtures,
    enumerable: false,
    configurable: false,
    writable: false,
  });

  const defineLazyMode = (key: 'skip' | 'only' | 'fixme' | 'fail') => {
    if (mode[key]) return;
    let cached: TestType<Fixtures> | undefined;
    Object.defineProperty(fnObj, key, {
      enumerable: true,
      configurable: true,
      get() {
        return (cached ??= buildTestFn<Fixtures>(customFixtures, { ...mode, [key]: true }));
      },
    });
  };
  defineLazyMode('skip');
  defineLazyMode('only');
  defineLazyMode('fixme');
  defineLazyMode('fail');

  return fnObj;
}

function detailList<T>(value: T | T[] | undefined): T[] {
  if (value === undefined) return [];
  return Array.isArray(value) ? value : [value];
}

function fixtureChain(def: RegisteredFixture): RegisteredFixture[] {
  const chain: RegisteredFixture[] = [];
  for (let cur: RegisteredFixture | undefined = def; cur; cur = cur.parent) {
    chain.unshift(cur);
  }
  return chain;
}

function mergeFixtureLayers(
  existing: RegisteredFixture | undefined,
  incoming: RegisteredFixture
): RegisteredFixture {
  if (!existing) {
    return incoming;
  }
  const seenOrigins = new Set<RegisteredFixture>();
  for (const layer of fixtureChain(existing)) {
    seenOrigins.add(layer.origin ?? layer);
  }
  let head = existing;
  for (const layer of fixtureChain(incoming)) {
    const orig = layer.origin ?? layer;
    if (seenOrigins.has(orig)) continue;
    seenOrigins.add(orig);
    head = { ...layer, parent: head, origin: orig };
  }
  return head;
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function mergeTests<T extends readonly TestType<any>[]>(
  ...tests: T
): TestType<MergedTestFixtures<T>> {
  const merged: Record<string, RegisteredFixture> = {};
  for (const t of tests) {
    const fixtures = (t as unknown as Record<symbol, Record<string, RegisteredFixture> | undefined>)?.[
      CUSTOM_FIXTURES
    ];
    if (!fixtures) continue;
    for (const [name, def] of Object.entries(fixtures)) {
      merged[name] = mergeFixtureLayers(merged[name], def);
    }
  }
  return buildTestFn<MergedTestFixtures<T>>(merged);
}

export const test: TestType<BuiltinFixtures> = buildTestFn<BuiltinFixtures>({});

