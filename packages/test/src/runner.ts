import type {
  BuiltinFixtures,
  PlayRightUseOptions,
  TestInfo,
} from './types.ts';

export type FixtureDef<Fixtures, V> = (
  fixtures: Fixtures,
  use: (value: V) => Promise<void>,
  testInfo: TestInfo
) => Promise<void> | void;

export type FixtureDefinitions<Base, Custom> = {
  [K in keyof Custom]: FixtureDef<Base & Custom, Custom[K]>;
};

export interface TestScopeHooks {
  id: number;
  beforeAllHooks: Array<(fixtures: Record<string, unknown>) => Promise<void> | void>;
  afterAllHooks: Array<(fixtures: Record<string, unknown>) => Promise<void> | void>;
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
  timeoutMs?: number;
  useOptions: PlayRightUseOptions;
  customFixtures: Record<string, FixtureDef<Record<string, unknown>, unknown>>;
  beforeEachHooks: Array<(fixtures: Record<string, unknown>, info: TestInfo) => Promise<void> | void>;
  afterEachHooks: Array<(fixtures: Record<string, unknown>, info: TestInfo) => Promise<void> | void>;
  beforeAllHooks: Array<(fixtures: Record<string, unknown>) => Promise<void> | void>;
  afterAllHooks: Array<(fixtures: Record<string, unknown>) => Promise<void> | void>;
  scopes: TestScopeHooks[];
  fn: (fixtures: Record<string, unknown>, testInfo: TestInfo) => Promise<void> | void;
}

interface DescribeScope {
  scopeId: number;
  titlePath: string[];
  useOptions: PlayRightUseOptions;
  beforeEachHooks: RegisteredTest['beforeEachHooks'];
  afterEachHooks: RegisteredTest['afterEachHooks'];
  beforeAllHooks: RegisteredTest['beforeAllHooks'];
  afterAllHooks: RegisteredTest['afterAllHooks'];
  skip?: boolean;
  only?: boolean;
  fixme?: boolean;
  timeoutMs?: number;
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
  skip(title: string, fn: () => void): void;
  only(title: string, fn: () => void): void;
  fixme(title: string, fn: () => void): void;
}

export interface TestType<Fixtures = BuiltinFixtures> {
  (
    title: string,
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  describe: DescribeFn;
  beforeAll(
    fn: (fixtures: Omit<Fixtures, 'page' | 'context'>) => Promise<void> | void
  ): void;
  afterAll(
    fn: (fixtures: Omit<Fixtures, 'page' | 'context'>) => Promise<void> | void
  ): void;
  beforeEach(
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  afterEach(
    fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void
  ): void;
  skip: TestType<Fixtures> & ((condition?: boolean, reason?: string) => void);
  only: TestType<Fixtures>;
  fixme: TestType<Fixtures>;
  step<T>(title: string, body: () => Promise<T>): Promise<T>;
  use(options: PlayRightUseOptions): void;
  setTimeout(timeout: number): void;
  extend<Custom extends Record<string, unknown>>(
    fixtures: FixtureDefinitions<Fixtures, Custom>
  ): TestType<Fixtures & Custom>;
}

function buildTestFn<Fixtures>(
  customFixtures: Record<string, FixtureDef<Record<string, unknown>, unknown>>,
  mode: { skip?: boolean; only?: boolean; fixme?: boolean } = {}
): TestType<Fixtures> {
  const register = (
    titleOrCond: string | boolean | undefined,
    fnOrReason?:
      | ((fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void)
      | string
  ) => {
    const reg = getRegistry();
    const scope = topScope();
    if (typeof titleOrCond === 'boolean' || titleOrCond === undefined) {
      if (titleOrCond === true) {
        // Dynamic skip inside a test body
        throw new Error(`__PR_SKIP__:${typeof fnOrReason === 'string' ? fnOrReason : ''}`);
      }
      return;
    }
    if (typeof fnOrReason !== 'function') {
      throw new Error('test(title, fn) requires a test body function');
    }

    const allBeforeEach = reg.scopeStack.flatMap((s) => s.beforeEachHooks);
    const allAfterEach = [...reg.scopeStack].reverse().flatMap((s) => s.afterEachHooks);
    const allBeforeAll = reg.scopeStack.flatMap((s) => s.beforeAllHooks);
    const allAfterAll = [...reg.scopeStack].reverse().flatMap((s) => s.afterAllHooks);
    const scopeSkip = reg.scopeStack.some((s) => !!s.skip || !!s.fixme);
    const scopeFixme = reg.scopeStack.some((s) => !!s.fixme);
    const scopeOnly = reg.scopeStack.some((s) => !!s.only);
    const scopes: TestScopeHooks[] = reg.scopeStack.map((s) => ({
      id: s.scopeId,
      beforeAllHooks: s.beforeAllHooks,
      afterAllHooks: s.afterAllHooks,
    }));

    if (mode.only || scopeOnly) {
      reg.hasOnly = true;
    }
    reg.tests.push({
      id: reg.nextId++,
      title: titleOrCond,
      titlePath: [...scope.titlePath, titleOrCond],
      file: reg.currentFile,
      line: callerLine(),
      skip: !!mode.skip || !!mode.fixme || scopeSkip,
      only: !!mode.only || scopeOnly,
      fixme: !!mode.fixme || scopeFixme,
      timeoutMs: mergedTimeoutMs(),
      useOptions: mergedUseOptions(),
      customFixtures,
      beforeEachHooks: allBeforeEach,
      afterEachHooks: allAfterEach,
      beforeAllHooks: allBeforeAll,
      afterAllHooks: allAfterAll,
      scopes,
      fn: fnOrReason as RegisteredTest['fn'],
    });
  };

  const fnObj = register as unknown as TestType<Fixtures>;

  const pushDescribe = (
    title: string,
    body: () => void,
    dMode: { skip?: boolean; only?: boolean; fixme?: boolean }
  ) => {
    const reg = getRegistry();
    const parent = topScope();
    if (mode.only || dMode.only) {
      reg.hasOnly = true;
    }
    reg.scopeStack.push({
      scopeId: reg.nextScopeId++,
      titlePath: [...parent.titlePath, title],
      useOptions: {},
      beforeEachHooks: [],
      afterEachHooks: [],
      beforeAllHooks: [],
      afterAllHooks: [],
      skip: !!mode.skip || !!dMode.skip,
      only: !!mode.only || !!dMode.only,
      fixme: !!mode.fixme || !!dMode.fixme,
    });
    try {
      body();
    } finally {
      reg.scopeStack.pop();
    }
  };

  const describeFn = ((title: string, body: () => void) =>
    pushDescribe(title, body, {})) as DescribeFn;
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

  fnObj.step = async <T>(_title: string, body: () => Promise<T>): Promise<T> => {
    return await body();
  };

  fnObj.extend = <Custom extends Record<string, unknown>>(
    fixtures: FixtureDefinitions<Fixtures, Custom>
  ): TestType<Fixtures & Custom> => {
    return buildTestFn<Fixtures & Custom>(
      {
        ...customFixtures,
        ...(fixtures as unknown as Record<
          string,
          FixtureDef<Record<string, unknown>, unknown>
        >),
      },
      mode
    );
  };

  if (!mode.skip) {
    fnObj.skip = buildTestFn<Fixtures>(customFixtures, { ...mode, skip: true }) as TestType<Fixtures> & ((condition?: boolean, reason?: string) => void);
  }
  if (!mode.only) {
    fnObj.only = buildTestFn<Fixtures>(customFixtures, { ...mode, only: true });
  }
  if (!mode.fixme) {
    fnObj.fixme = buildTestFn<Fixtures>(customFixtures, { ...mode, fixme: true });
  }

  return fnObj;
}

export const test: TestType<BuiltinFixtures> = buildTestFn<BuiltinFixtures>({});
