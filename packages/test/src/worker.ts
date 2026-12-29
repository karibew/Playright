import { WorkerFixtures } from './workerFixtures.ts';
import { once } from 'node:events';
import { createHash, randomUUID } from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import { createRequire } from 'node:module';
import path from 'node:path';
import readline from 'node:readline';
import { pathToFileURL } from 'node:url';
import { API_CALL_SITE, pendingApiCall, runInApiCallScope } from './apiCall.ts';
import {
  APIRequestContextImpl,
  contextCookieStore,
  jarCookieStore,
} from './apiRequest.ts';
import type { MockVaultSession } from './mock-vault.ts';
import { getActiveExpectContext, setActiveExpectContext } from './expect.ts';
import {
  abortRunningTest,
  beginTestAbortScope,
  DaemonSocketClient,
  endTestAbortScope,
  isPlayRightRpcError,
  liftTestAbort,
  PlayRightRpcError,
  raceTestAbort,
  setTestDeadline,
  TestAbortedError,
  isTestAbortedError,
} from './ipc.ts';
import { CookieJar, type StorageStateLike } from './cookieJar.ts';
import { BrowserCDPSessionImpl } from './cdpSession.ts';
import { getCachedBrowserVersion, setCachedBrowserVersion, warmEngine } from './warmup.ts';
import { BrowserContextImpl } from './browserContext.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import { PageImpl, viewportOf } from './page.ts';
import {
  fixtureParamNames,
  validateFixtureSignatures,
  hookLocation,
  resetRegistry,
  type RegisteredTest,
  type SuiteRegistry,
  type TestScopeHooks,
  type RegisteredFixture,
} from './runner.ts';
import { getTestIdAttribute, selectors } from './selectors.ts';
import { sanitizeForFilePath, SimpleEventEmitter } from './utils.ts';
import type {
  AddCookieInput,
  APIRequestNewContextOptions,
  Browser,
  BrowserTracingOptions,
  CDPSession,
  EngineName,
  MatrixCellInfo,
  NewContextOptions,
  Page,
  PlayRightConfig,
  PlayRightUseOptions,
  RecordVideoOptions,
  TestInfo,
  TraceMode,
  VideoMode,
  WorkerInfo,
} from './types.ts';

interface WorkerJob {
  webServerOrigins?: Array<string | null>;
  socketPath: string;
  configPath?: string | null;
  specFiles: string[];
  grep?: string | null;
  grepInvert?: string | null;
  lineFilter?: number | null;
  lineFilters?: Record<string, number | number[]> | null;
  projectName?: string | null;
  projectIndex?: number;
  projectUse?: PlayRightUseOptions | null;
  engineOverride?: EngineName | null;
  /** Active `--matrix` cell metadata propagated from the Rust test runner. */
  matrixCell?: MatrixCellInfo | null;
  updateSnapshots: boolean;
  retries?: number | null;
  /** Optional per-project retries override when CLI `--retries` is not explicitly set. */
  projectRetries?: number | null;
  forbidOnly?: boolean;
  resultsDir: string;
  retentionDir?: string;
  /** When set, this process only runs the config's global setup / teardown modules. */
  globalHooks?: { setup?: string | string[] | null; teardown?: string | string[] | null } | null;
  workerIndex?: number;
  workerIndexStride?: number;
  maxFailures?: number;
  parallelIndex?: number;
  /** Tests a crashed worker already reported: its replacement must not run them again. */
  excludeTests?: Array<{ file: string; line: number; titlePath: string[] }>;
  /** When non-empty (`--last-failed`), only run tests whose file + titlePath match an entry. */
  includeTests?: Array<{ file: string; titlePath: string[] }>;
  /**
   * Tests whose previous worker the coordinator had to kill (a blocked event loop): the attempt to
   * start with, and how the killed attempt failed, in case no retry is left.
   */
  resumeAttempts?: Array<{
    file: string;
    line: number;
    titlePath: string[];
    attempt: number;
    errorMessage: string;
    durationMs: number;
  }>;
  /**
   * Only load the spec files and report how many tests of each the filters select, without
   * running any: the coordinator needs it to tell which projects bring in their dependencies.
   */
  collectOnly?: boolean;
  /** When true together with `collectOnly`, also emit full test descriptors for `--list`. */
  listOnly?: boolean;
  /** When true together with `collectOnly`, emit per-file execution units for parallel scheduling. */
  collectUnits?: boolean;
  /** When non-empty, only run tests whose registration `id` is in this list. */
  onlyTestIds?: number[];
  /** Which repetition of its tests this worker runs (`--repeat-each`). */
  repeatEachIndex?: number;
  /** CLI `--timeout` override (ms), superseding `project.timeout` and `config.timeout`. */
  timeoutMs?: number | null;
  /** Optional per-project timeout override (ms) when CLI `--timeout` is not explicitly set. */
  projectTimeoutMs?: number | null;
  /** Resolved config metadata (user `config.metadata` merged with `captureGitInfo`). */
  metadata?: Record<string, unknown> | null;
}

interface TestResultEvent {
  awaitFailureDecision?: boolean;
  type: 'test_result';
  file: string;
  line: number;
  title: string;
  titlePath: string[];
  projectName: string;
  engine: string;
  status: 'passed' | 'failed' | 'skipped';
  retry?: number;
  durationMs: number;
  errorMessage?: string;
  /** `file:line:column` of the failing statement inside the spec. */
  errorLocation?: string;
  locator?: string;
  expected?: string;
  actual?: string;
  nearMatches?: Array<{
    ref_id: number;
    role: string;
    name: string;
    test_id?: string;
    placeholder?: string;
  }>;
  failureSomPath?: string;
  diffPaths?: { expected: string; actual: string; diff?: string };
  telemetryEvents: Array<Record<string, unknown>>;
  visitedRoutes?: string[];
  attachments?: Array<{ name: string; contentType: string; path?: string }>;
}

/**
 * Tells the coordinator what is in flight, so that a worker that dies can be replaced: the test
 * it was running fails with its error, and the files it had not finished go to a new worker.
 */
type WorkerProgressEvent =
  | { type: 'worker_teardown'; timeoutMs: number }
  | { type: 'worker_index'; index: number }
  | { type: 'tests_not_run'; count: number }
  | { type: 'collection_error'; message: string }
  | {
      type: 'test_begin';
      file: string;
      line: number;
      title: string;
      titlePath: string[];
      projectName: string;
      engine: string;
      timeoutMs?: number;
    }
  | { type: 'test_timeout'; timeoutMs: number; resetClock?: boolean; retry?: number }
  | { type: 'test_teardown'; timedOut?: boolean }
  | { type: 'file_loaded'; file: string }
  | { type: 'file_done'; file: string }
  | { type: 'job_done'; ok: boolean; had_failure?: boolean; error?: string }
  | { type: 'worker_teardown_error'; error: string };

/** Lower bound of the engine warm-up: a cold Chromium or WebKit can take a while to start. */
const WARMUP_MIN_BOUND_MS = 60_000;

function emitEvent(ev: TestResultEvent | WorkerProgressEvent): void {
  process.stdout.write(`__PR_EVENT__:${JSON.stringify(ev)}\n`);
}

function matrixCellUseOverrides(cell: MatrixCellInfo | null | undefined): PlayRightUseOptions {
  if (!cell) return {};
  return {
    viewport: { width: cell.width, height: cell.height },
    colorScheme: cell.theme,
    engine: cell.engine,
    isMobile: cell.isMobile,
    hasTouch: cell.hasTouch,
    deviceScaleFactor: cell.deviceScaleFactor,
  };
}

function buildMatrixSnapshotPath(opts: {
  absFile: string;
  snapshotDir: string;
  projectName: string;
  segments: string[];
}): string {
  const baseDir = path.join(
    path.dirname(opts.absFile),
    opts.snapshotDir,
    path.basename(opts.absFile)
  );
  const flat = opts.segments
    .flatMap((s) => s.split(/[/\\]+/))
    .filter((s) => Boolean(s) && s !== '.' && s !== '..');
  if (flat.length === 0) return baseDir;
  const safeProject =
    sanitizeForFilePath(opts.projectName).replace(/^-+|-+$/g, '') || 'matrix';
  const dirs = flat
    .slice(0, -1)
    .map((s) => sanitizeForFilePath(s).replace(/^-+|-+$/g, ''))
    .filter(Boolean);
  const last = flat[flat.length - 1];
  const rawExt = path.extname(last);
  const safeExt = /^\.[a-zA-Z0-9]+$/.test(rawExt) ? rawExt : '';
  const stem = safeExt ? last.slice(0, -safeExt.length) : last;
  const safeStem = sanitizeForFilePath(stem).replace(/^-+|-+$/g, '') || 'snapshot';
  return path.join(baseDir, ...dirs, `${safeProject}-${safeStem}${safeExt}`);
}

function expandSnapshotPathTemplate(opts: {
  template: string;
  testDir: string;
  snapshotDir: string;
  absFile: string;
  projectName: string;
  titlePath: string[];
  segments: string[];
}): string {
  const relFile = path.relative(opts.testDir, opts.absFile);
  const testFileDir = path.dirname(relFile);
  const testFileName = path.basename(opts.absFile);
  const sanitizedProject = opts.projectName ? sanitizeForFilePath(opts.projectName) : '';
  const sanitizedTestName = sanitizeForFilePath(opts.titlePath.join('-'));
  const flat = opts.segments.flatMap((s) => s.split(/[/\\]+/)).filter(Boolean);
  let arg = '';
  let ext = '';
  if (flat.length > 0) {
    const last = flat[flat.length - 1];
    ext = path.extname(last);
    const lastNoExt = ext ? last.slice(0, -ext.length) : last;
    arg = [...flat.slice(0, -1), lastNoExt].map(sanitizeForFilePath).join(path.sep);
  }
  const values: Record<string, string> = {
    snapshotDir: opts.snapshotDir,
    testDir: opts.testDir,
    platform: process.platform,
    snapshotSuffix: process.platform,
    projectName: sanitizedProject,
    testName: sanitizedTestName,
    testFilePath: relFile,
    testFileDir,
    testFileName,
    arg,
    ext,
  };
  const expanded = opts.template.replace(
    /\{(-?)(snapshotDir|testDir|platform|snapshotSuffix|projectName|testName|testFilePath|testFileDir|testFileName|arg|ext)\}/g,
    (_m, dash: string, key: string) => {
      const val = values[key] ?? '';
      if (dash) return val ? `-${val}` : '';
      return val;
    }
  );
  return path.resolve(opts.testDir, expanded);
}

/** Reads a `storageState` option: a path (relative to the config's directory) or an object. */
async function loadStorageState(
  state: string | StorageStateLike | undefined,
  configDir: string
): Promise<StorageStateLike | undefined> {
  if (state === undefined || state === null) return undefined;
  if (typeof state === 'string') {
    return JSON.parse(await fs.readFile(path.resolve(configDir, state), 'utf8')) as StorageStateLike;
  }
  return state;
}

type ResolvedVideoConfig = {
  mode: VideoMode;
  size?: { width: number; height: number };
};

function resolveVideoConfig(raw: PlayRightUseOptions['video']): ResolvedVideoConfig {
  if (!raw) return { mode: 'off' };
  if (typeof raw === 'string') {
    const mode = raw as VideoMode;
    if (
      mode === 'off' ||
      mode === 'on' ||
      mode === 'retain-on-failure' ||
      mode === 'on-first-retry' ||
      mode === 'on-all-retries'
    ) {
      return { mode };
    }
    return { mode: 'off' };
  }
  if (typeof raw === 'object' && 'mode' in raw && typeof raw.mode === 'string') {
    return {
      mode: raw.mode as VideoMode,
      size: raw.size,
    };
  }
  return { mode: 'off' };
}

function shouldRecordVideo(mode: VideoMode, retry: number): boolean {
  switch (mode) {
    case 'on':
    case 'retain-on-failure':
      return true;
    case 'on-first-retry':
      return retry === 1;
    case 'on-all-retries':
      return retry >= 1;
    case 'off':
    default:
      return false;
  }
}

type ResolvedTraceConfig = {
  mode: TraceMode;
  screenshots: boolean;
  snapshots: boolean;
  sources: boolean;
  attachments: boolean;
};

function resolveTraceConfig(raw: PlayRightUseOptions['trace']): ResolvedTraceConfig {
  const defaults = {
    screenshots: true,
    snapshots: true,
    sources: true,
    attachments: true,
  };
  if (!raw) return { mode: 'off', ...defaults };
  const isValidMode = (m: string): m is TraceMode =>
    m === 'off' ||
    m === 'on' ||
    m === 'retain-on-failure' ||
    m === 'on-first-retry' ||
    m === 'on-all-retries' ||
    m === 'retain-on-first-failure';
  if (typeof raw === 'string') {
    return { mode: isValidMode(raw) ? raw : 'off', ...defaults };
  }
  if (typeof raw === 'object' && 'mode' in raw && typeof raw.mode === 'string') {
    return {
      mode: isValidMode(raw.mode) ? raw.mode : 'off',
      screenshots: raw.screenshots ?? true,
      snapshots: raw.snapshots ?? true,
      sources: raw.sources ?? true,
      attachments: raw.attachments ?? true,
    };
  }
  return { mode: 'off', ...defaults };
}

function shouldRecordTrace(mode: TraceMode, retry: number): boolean {
  switch (mode) {
    case 'on':
    case 'retain-on-failure':
      return true;
    case 'retain-on-first-failure':
      return retry === 0;
    case 'on-first-retry':
      return retry === 1;
    case 'on-all-retries':
      return retry >= 1;
    case 'off':
    default:
      return false;
  }
}

function shouldRetainTrace(mode: TraceMode, retry: number, attemptFailed: boolean): boolean {
  switch (mode) {
    case 'on':
      return true;
    case 'on-first-retry':
      return retry === 1;
    case 'on-all-retries':
      return retry >= 1;
    case 'retain-on-failure':
      return attemptFailed;
    case 'retain-on-first-failure':
      return retry === 0 && attemptFailed;
    case 'off':
    default:
      return false;
  }
}

/**
 * Resolves the target PlayRight engine from explicit `engine` or Playwright's
 * `defaultBrowserType` (from `devices[...]` presets), rejecting `'firefox'` (and any
 * other unsupported engine) with a clear `UnsupportedByEngine` error.
 */
function resolveContextEngine(
  fallbackEngine: EngineName,
  opts?: { engine?: EngineName; defaultBrowserType?: string } | null
): EngineName {
  if (opts?.engine) return opts.engine;
  if (opts?.defaultBrowserType !== undefined) {
    if (opts.defaultBrowserType === 'chromium') return 'chromium';
    if (opts.defaultBrowserType === 'webkit') return 'webkit';
    const raw = String(opts.defaultBrowserType).replace(/[\x00-\x1f\x7f]/g, '').slice(0, 64);
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        `UnsupportedByEngine: PlayRight does not support browser engine "${raw}" ` +
        `(requested via defaultBrowserType). Use "chromium" or "webkit", or pass an explicit \`engine\` option.`,
      retryable: false,
    });
  }
  return fallbackEngine;
}

function resolveEngine(
  explicitOverride: EngineName | null | undefined,
  useOpts?: { engine?: EngineName; defaultBrowserType?: string } | null
): EngineName {
  if (explicitOverride) return explicitOverride;
  return resolveContextEngine('chromium', useOpts);
}

/** Leases a browser context from the daemon with the test's options and seeds its storage. */
async function leaseBrowserContext(
  client: DaemonSocketClient,
  socketPath: string,
  engine: EngineName,
  useOpts: PlayRightUseOptions,
  configDir: string,
  recordVideo?: RecordVideoOptions
): Promise<{ sessionId: string; page: PageImpl; context: BrowserContextImpl }> {
  const rawLease = client.send(
    'default',
    'lease_test_context',
    {
      engine,
      viewport: useOpts.viewport
        ? {
            width: useOpts.viewport.width,
            height: useOpts.viewport.height,
            device_scale_factor: useOpts.deviceScaleFactor ?? 1.0,
          }
        : undefined,
      color_scheme: useOpts.colorScheme,
      reduced_motion: useOpts.reducedMotion,
      forced_colors: useOpts.forcedColors,
      contrast: useOpts.contrast,
      device_scale_factor: useOpts.deviceScaleFactor,
      locale: useOpts.locale,
      timezone_id: useOpts.timezoneId,
      extra_headers: useOpts.extraHTTPHeaders ?? {},
      as_profile: useOpts.as,
      ignore_https_errors: !!useOpts.ignoreHTTPSErrors,
      offline: !!useOpts.offline,
      geolocation: useOpts.geolocation ?? undefined,
      user_agent: useOpts.userAgent,
      is_mobile: !!useOpts.isMobile,
      has_touch: !!useOpts.hasTouch,
      http_credentials: useOpts.httpCredentials ?? undefined,
      javascript_enabled: useOpts.javaScriptEnabled ?? true,
      permissions: useOpts.permissions ?? [],
      accept_downloads: useOpts.acceptDownloads ?? true,
      proxy: useOpts.proxy ?? undefined,
      record_video: recordVideo
        ? {
            dir: path.resolve(recordVideo.dir),
            ...(recordVideo.size ? { size: recordVideo.size } : {}),
          }
        : undefined,
    },
    { privileged: true }
  );
  let leaseAborted = false;
  let leaseResp;
  try {
    leaseResp = await raceTestAbort(rawLease);
  } catch (err) {
    leaseAborted = true;
    void rawLease
      .then(async (lateResp) => {
        if (!leaseAborted) return;
        const lateSid = (lateResp.data?.payload as { session_id?: string } | undefined)?.session_id;
        if (lateSid) {
          await client.send(lateSid, 'release_test_context', {}, { privileged: true });
        }
      })
      .catch(() => undefined);
    throw err;
  }
  const leased = leaseResp.data?.payload as {
    session_id: string;
    viewport?: unknown;
    video_path?: string | null;
    browser_version?: string | null;
  };
  if (leased.browser_version) {
    setCachedBrowserVersion(engine, leased.browser_version);
  }
  const sessionId = leased.session_id;
  const page = new PageImpl(client, socketPath, sessionId, {
    baseURL: useOpts.baseURL,
    // The daemon reports the viewport it applied: the configured one or its own default.
    viewport: viewportOf(leased.viewport),
    actionTimeout: useOpts.actionTimeout,
    navigationTimeout: useOpts.navigationTimeout,
    settleMode: useOpts.settleMode,
    videoPath: leased.video_path ?? null,
    slowMo: useOpts.launchOptions?.slowMo,
  });
  const context = new BrowserContextImpl(page);
  context.engineName = engine;
  // `context.request` / `page.request`: the context's own cookies, as in Playwright.
  context.request = new APIRequestContextImpl({
    baseURL: useOpts.baseURL,
    extraHTTPHeaders: useOpts.extraHTTPHeaders,
    ignoreHTTPSErrors: useOpts.ignoreHTTPSErrors,
    cookies: contextCookieStore(context),
  });
  if (useOpts.recordHar) {
    await context.startHarRecording(useOpts.recordHar, configDir);
  }
  try {
    const rawState = await loadStorageState(useOpts.storageState as string | StorageStateLike | undefined, configDir);
    if (Array.isArray(rawState?.cookies) && rawState.cookies.length > 0) {
      await context.addCookies(rawState.cookies as AddCookieInput[]);
    }
    if (Array.isArray(rawState?.origins) && rawState.origins.length > 0) {
      const origins = rawState.origins
        .filter((o) => {
          if (!o || typeof o.origin !== 'string') return false;
          const hasLs = Array.isArray(o.localStorage) && o.localStorage.length > 0;
          const hasIdb = Array.isArray(o.indexedDB) && o.indexedDB.length > 0;
          return hasLs || hasIdb;
        })
        .map((o) => ({
          origin: o.origin,
          localStorage: Array.isArray(o.localStorage) ? o.localStorage : [],
          ...(Array.isArray(o.indexedDB) && o.indexedDB.length > 0 ? { indexedDB: o.indexedDB } : {}),
        }));
      if (origins.length > 0) {
        await client.send(sessionId, 'context_seed_storage_origins', { origins });
      }
    }
  } catch (err) {
    // The caller never gets the lease: give it back now.
    try {
      await context.close();
      await client.send(sessionId, 'release_test_context', {}, { privileged: true });
    } catch {
      // Best-effort release
    }
    throw err;
  }
  return { sessionId, page, context };
}

/**
 * The `browser` fixture: `newContext()` leases another context, with the given options over
 * `baseUse()` (the options the test's own context was made with), as in Playwright.
 */
function makeBrowser(args: {
  client: DaemonSocketClient;
  socketPath: string;
  engine: EngineName;
  configDir: string;
  baseUse: () => PlayRightUseOptions;
  mainContext: () => BrowserContextImpl | null;
  extraContexts: BrowserContextImpl[];
  extraTracedContexts?: BrowserContextImpl[];
  autoTrace?: () => {
    enabled: boolean;
    screenshots: boolean;
    snapshots: boolean;
    sources: boolean;
    title: string;
  };
  browserCdpSessions?: BrowserCDPSessionImpl[];
  browserTracingState?: { active: boolean };
  engineError?: Error | null;
  ensureWarmed?: (targetEngine?: EngineName) => Promise<void>;
  onVisitedRoutes?: (routes: string[]) => void;
}): Browser {
  let tracingPath: string | null = null;
  let connected = true;
  const emitter = new SimpleEventEmitter();
  const browser: Browser = {
    newContext: async (o: NewContextOptions = {}) => {
      assertSupportedOptions('browser.newContext', o);
      if (args.engineError && !o.engine && o.defaultBrowserType === undefined) {
        throw args.engineError;
      }
      const contextEngine = resolveContextEngine(args.engine, o);
      if (args.ensureWarmed) await args.ensureWarmed(contextEngine);
      const ctxOpts: PlayRightUseOptions = { ...args.baseUse() };
      if (!('recordHar' in o)) {
        delete ctxOpts.recordHar;
      }
      for (const [k, v] of Object.entries(o)) {
        if (k !== 'recordVideo') {
          (ctxOpts as Record<string, unknown>)[k] = v;
        }
      }
      const extra = await leaseBrowserContext(
        args.client,
        args.socketPath,
        contextEngine,
        ctxOpts,
        args.configDir,
        o.recordVideo
      );
      extra.context.setBrowser(browser);
      extra.context.deferPrimaryPage();
      extra.context.onClose(async () => {
        try {
          const rel = await args.client.send(extra.sessionId, 'release_test_context', {}, { privileged: true });
          if (Array.isArray(rel.visited_routes) && rel.visited_routes.length > 0) {
            args.onVisitedRoutes?.(rel.visited_routes);
          }
        } catch {
          // Best-effort release
        }
      });
      const traceCfg = args.autoTrace?.();
      if (traceCfg?.enabled) {
        await extra.context.tracing.start({
          title: traceCfg.title,
          screenshots: traceCfg.screenshots,
          snapshots: traceCfg.snapshots,
          sources: traceCfg.sources,
        });
        args.extraTracedContexts?.push(extra.context);
      }
      args.extraContexts.push(extra.context);
      return extra.context;
    },
    newPage: async (o?: NewContextOptions) => (await browser.newContext(o)).newPage(),
    contexts: () => {
      const main = args.mainContext();
      return [...(main ? [main] : []), ...args.extraContexts].filter((c) => !c.isClosed());
    },
    browserType: () => ({ name: () => args.engine }),
    version: () => getCachedBrowserVersion(args.engine),
    isConnected: () => connected,
    close: async () => {
      if (!connected) return;
      connected = false;
      const toClose = [...args.extraContexts];
      for (const c of toClose) {
        if (!c.isClosed()) {
          await c.close().catch(() => undefined);
        }
      }
      emitter.emitEvent('disconnected', [browser]);
    },
    on(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, false);
      return browser;
    },
    once(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, true);
      return browser;
    },
    off(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.removeEventListener(event, listener);
      return browser;
    },
    addListener(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, false);
      return browser;
    },
    removeListener(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.removeEventListener(event, listener);
      return browser;
    },
    prependListener(event: string, listener: (...a: unknown[]) => unknown) {
      emitter.prependEventListener(event, listener, false);
      return browser;
    },
    removeAllListeners(event?: string) {
      emitter.removeAllEventListeners(event);
      return browser;
    },
    listenerCount(event: string) {
      return emitter.listenerCount(event);
    },
    newBrowserCDPSession: async (): Promise<CDPSession> => {
      if (args.engineError) throw args.engineError;
      if (args.ensureWarmed) await args.ensureWarmed();
      const session = await BrowserCDPSessionImpl.attach({
        client: args.client,
        socketPath: args.socketPath,
        engine: args.engine,
      });
      args.browserCdpSessions?.push(session);
      return session;
    },
    startTracing: async (page?: Page, options?: BrowserTracingOptions): Promise<void> => {
      if (args.engineError) throw args.engineError;
      if (args.ensureWarmed) await args.ensureWarmed();
      // Support both standard `startTracing(page?, options?)` and `startTracing(options)` if someone omits `page`.
      let opts = options;
      if (
        opts === undefined &&
        page !== undefined &&
        typeof page === 'object' &&
        page !== null &&
        !('goto' in page)
      ) {
        opts = page as unknown as BrowserTracingOptions;
      }
      await args.client.send('default', 'browser_start_tracing', {
        engine: args.engine,
        screenshots: !!opts?.screenshots,
        ...(opts?.categories ? { categories: opts.categories } : {}),
      });
      tracingPath = opts?.path ?? null;
      if (args.browserTracingState) args.browserTracingState.active = true;
    },
    stopTracing: async (): Promise<Buffer> => {
      const outPath = tracingPath;
      tracingPath = null;
      if (args.browserTracingState) args.browserTracingState.active = false;
      const resp = await args.client.send('default', 'browser_stop_tracing', {
        engine: args.engine,
      });
      const b64 = (resp.data?.payload as { base64?: string } | undefined)?.base64;
      if (typeof b64 !== 'string') {
        throw new Error('browser.stopTracing: playrightd returned no trace payload');
      }
      const buf = Buffer.from(b64, 'base64');
      if (outPath) {
        const resolved = path.resolve(outPath);
        const dir = path.dirname(resolved);
        await fs.mkdir(dir, { recursive: true });
        const tmpPath = path.join(
          dir,
          `${path.basename(resolved)}.playright-${process.pid}-${randomUUID()}.tmp`
        );
        try {
          await fs.writeFile(tmpPath, buf);
          await fs.rename(tmpPath, resolved);
        } catch (err) {
          await fs.unlink(tmpPath).catch(() => undefined);
          throw err;
        }
      }
      return buf;
    },
  };
  return browser;
}

async function closeContexts(contexts: BrowserContextImpl[]): Promise<void> {
  for (const c of contexts) {
    try {
      await c.close();
    } catch {
      // Best-effort cleanup
    }
  }
}

function slugify(parts: string[]): string {
  return parts
    .join('-')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')
    .slice(0, 80);
}

// Body attachments are generated here. An attachment supplied by path belongs
// to the caller and never comes through this function. Match retention::Record
// exactly, including 64-bit inode numbers that may exceed Number.MAX_SAFE_INTEGER.
async function writeAttachment(job: WorkerJob, target: string, body: Buffer): Promise<string> {
  if (!job.retentionDir) {
    await fs.writeFile(target, body);
    return target;
  }
  const file = await fs.open(target, 'wx', 0o600).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== 'EEXIST') throw error;
    target += `-${randomUUID()}`;
    return fs.open(target, 'wx', 0o600);
  });
  try {
    await file.writeFile(body);
    const stat = await file.stat({ bigint: true });
    const absolute = await fs.realpath(target);
    const key = createHash('sha256').update(absolute).digest('hex');
    const record = `{"path":${JSON.stringify(absolute)},"kind":"results","pid":${process.pid},` +
      `"dev":${stat.dev},"ino":${stat.ino},"ctime":${stat.ctimeNs / 1000000000n},"ctime_ns":${stat.ctimeNs % 1000000000n}}`;
    const tmp = path.join(job.retentionDir, `${key}.${randomUUID()}.new`);
    await fs.writeFile(tmp, record, { flag: 'wx', mode: 0o600 });
    await fs.rename(tmp, path.join(job.retentionDir, `${key}.json`));
    return target;
  } finally {
    await file.close();
  }
}

function hookDiagnostic(message: string, location?: { file: string; line: number; column: number }): Error {
  if (!location) return new Error(message);
  const { file, line, column } = location;
  let excerpt = '';
  try {
    const source = fsSync.readFileSync(file, 'utf8').split(/\r?\n/)[line - 1];
    if (source !== undefined) excerpt = `\n> ${line} | ${source}`;
  } catch {
    // A source file may no longer be available when the timeout fires.
  }
  return new Error(`${message}\n    at ${file}:${line}:${column}${excerpt}`);
}

/** Position of the spec-file frame closest to where `err` was thrown. */
function errorLocationInSpec(err: unknown, specFile: string): string | undefined {
  if (!(err instanceof Error)) return undefined;
  const callSite = (err as unknown as Record<symbol, unknown>)[API_CALL_SITE];
  return (
    locationInStack(err.stack, specFile) ??
    (typeof callSite === 'string' ? locationInStack(callSite, specFile) : undefined)
  );
}

function locationInStack(stack: string | undefined, specFile: string): string | undefined {
  if (!stack) return undefined;
  const wanted = specFile.replace(/\\/g, '/');
  for (const raw of stack.split('\n')) {
    const line = raw.replace(/\\/g, '/');
    const at = line.indexOf(wanted);
    if (at < 0) continue;
    const m = line.slice(at + wanted.length).match(/^(?:\?[^:)]*)?:(\d+)(?::(\d+))?/);
    if (m) return `${specFile}:${m[1]}${m[2] ? `:${m[2]}` : ''}`;
  }
  return undefined;
}

/**
 * Fixtures this test needs, dependencies first: those its body and hooks destructure, those
 * they depend on in turn, and every `auto` fixture. Anything else is never set up.
 */
/**
 * `use` options the browser context and the `request` fixture are built from. Overriding one
 * with `test.extend` (e.g. per-worker `extraHTTPHeaders`) changes the context, as in Playwright,
 * so these fixtures are set up before `page` / `context` / `request` exist.
 */
const CONTEXT_OPTION_KEYS = [
  'baseURL',
  'storageState',
  'extraHTTPHeaders',
  'ignoreHTTPSErrors',
  'viewport',
  'deviceScaleFactor',
  'locale',
  'timezoneId',
  'colorScheme',
  'reducedMotion',
  'forcedColors',
  'contrast',
  'offline',
  'geolocation',
  'userAgent',
  'isMobile',
  'hasTouch',
  'httpCredentials',
  'javaScriptEnabled',
  'permissions',
  'acceptDownloads',
  'proxy',
  'recordHar',
  'trace',
  'video',
  'mock',
] as const;

interface SelectedFixtures {
  ordered: string[];
  optionPrefix: number;
  needsBrowserContext: boolean;
  needsBrowser: boolean;
  needsRequest: boolean;
}

function selectFixtures(t: RegisteredTest): SelectedFixtures {
  const defs = t.customFixtures;
  const runnable = Object.keys(defs).filter((k) => !defs[k].isOption);
  const wanted = new Set<string>();
  let everything = false;
  for (const fn of [
    t.fn,
    ...t.beforeEachHooks,
    ...t.afterEachHooks,
    ...(t.skipConditions ?? []).map((c) => c.fn),
    ...(t.failConditions ?? []).map((c) => c.fn),
  ]) {
    const names = fixtureParamNames(fn);
    if (names === null) everything = true;
    else for (const n of names) wanted.add(n);
  }
  for (const k of runnable) {
    if (defs[k].auto) wanted.add(k);
  }
  // Built-in fixtures build on each other: a test that only asks for `page` still gets an
  // overridden `context` (cookies, routes, init scripts set up there) and context options.
  const builtinDeps: Record<string, readonly string[]> = {
    page: ['context', ...CONTEXT_OPTION_KEYS],
    context: CONTEXT_OPTION_KEYS,
    browser: CONTEXT_OPTION_KEYS,
    request: CONTEXT_OPTION_KEYS,
  };
  // Compute transitive closure over both custom fixtures and built-in dependencies so
  // lazy browser/engine leasing accurately detects any custom fixture needing page/context/browser.
  const expanded = new Set<string>();
  const queue: string[] = everything ? [...runnable, ...wanted] : [...wanted];
  while (queue.length > 0) {
    const name = queue.pop()!;
    if (expanded.has(name)) continue;
    expanded.add(name);
    const bDeps = builtinDeps[name];
    if (bDeps) {
      for (const dep of bDeps) {
        if (!wanted.has(dep)) {
          wanted.add(dep);
          queue.push(dep);
        }
      }
    }
    const def = defs[name];
    if (def && !def.isOption) {
      for (let layer: RegisteredFixture | undefined = def; layer; layer = layer.parent) {
        if (layer.isOption) break;
        if (layer.deps === null) {
          everything = true;
        } else {
          for (const dep of layer.deps) {
            if (dep !== name && !wanted.has(dep)) {
              wanted.add(dep);
              queue.push(dep);
            }
          }
        }
      }
    }
  }
  const needsBrowserContext = everything || wanted.has('page') || wanted.has('context');
  const needsBrowser = everything || wanted.has('browser');
  const needsRequest = everything || wanted.has('request');
  if (needsBrowserContext || needsBrowser || needsRequest) {
    for (const k of CONTEXT_OPTION_KEYS) wanted.add(k);
  }
  const roots = everything ? runnable : runnable.filter((k) => wanted.has(k));
  const ordered: string[] = [];
  const seen = new Set<string>();
  const visit = (name: string) => {
    if (seen.has(name) || !defs[name] || defs[name].isOption) return;
    seen.add(name);
    // A fixture whose parameter list cannot be read gets every other fixture. Every layer
    // of an overridden fixture counts: an earlier override may need what the last one does not.
    for (let layer: RegisteredFixture | undefined = defs[name]; layer; layer = layer.parent) {
      if (layer.isOption) break;
      for (const dep of layer.deps ?? runnable) {
        if (dep !== name) visit(dep);
      }
    }
    ordered.push(name);
  };
  // Overridden context options (and what they need) first: the browser context is made
  // right after them, before any fixture that uses `page`, `context` or `request`.
  for (const k of CONTEXT_OPTION_KEYS) if (roots.includes(k)) visit(k);
  const optionPrefix = ordered.length;
  // Automatic worker fixtures wrap automatic test fixtures, which in turn
  // wrap fixtures requested explicitly by hooks or by the test.
  for (const k of roots) if (defs[k].auto && defs[k].scope === 'worker') visit(k);
  for (const k of roots) if (defs[k].auto) visit(k);
  for (const k of roots) visit(k);
  return { ordered, optionPrefix, needsBrowserContext, needsBrowser, needsRequest };
}

/**
 * The error of a test that ran out of time. Names the call it was waiting on, its locator and
 * the spec line that made it, as Playwright does:
 * `locator.click: Test timeout of 3000ms exceeded.\nCall log:\n  - waiting for getByRole(…)`.
 */
function testTimeoutError(ms: number): TestAbortedError {
  const text = `Test timeout of ${ms}ms exceeded.`;
  const call = pendingApiCall();
  if (!call) return new TestAbortedError(text);
  const err = new TestAbortedError(
    `${call.name}: ${text}${call.locator ? `\nCall log:\n  - waiting for ${call.locator}` : ''}`
  );
  const frames = call.stack.split('\n').slice(1).join('\n');
  if (frames) err.stack = `${err.name}: ${err.message}\n${frames}`;
  const ctx = getActiveExpectContext();
  if (ctx && call.locator) ctx.lastFailedLocator = call.locator;
  return err;
}

async function runWithFixtures(
  t: RegisteredTest,
  selected: SelectedFixtures,
  builtin: Record<string, unknown>,
  testInfo: TestInfo,
  timeoutMs: number,
  onTimeout: (err: TestAbortedError) => void,
  useOptions: Record<string, unknown>,
  workerFixtures: WorkerFixtures,
  workerInfo: WorkerInfo
): Promise<void> {
  const { ordered: keys, optionPrefix } = selected;
  const createBrowserFixtures = builtin.__createBrowserFixtures as
    | ((options: Record<string, unknown>) => Promise<Record<string, unknown>>)
    | undefined;
  const resolved: Record<string, unknown> = { ...builtin };
  delete resolved.__createBrowserFixtures;
  for (const [name, def] of Object.entries(t.customFixtures)) {
    for (let layer: RegisteredFixture | undefined = def; layer; layer = layer.parent) {
      if (layer.isOption) {
        // Config `use`, project `use` and `test.use()` merged, the most specific last.
        resolved[name] = name in useOptions ? useOptions[name] : layer.optionDefault;
        break;
      }
    }
  }
  let inAfterEach = false;
  let timedOut = false;
  let timeoutError: TestAbortedError | undefined;
  const plainDelay = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
  let idx = 0;
  let primaryError: unknown = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let rejectTimeout: ((err: Error) => void) | null = null;
  const timeoutRace = new Promise<never>((_resolve, reject) => {
    rejectTimeout = reject;
  });
  timeoutRace.catch(() => {});

  const disarm = () => {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
  };
  // The timeout always counts from the start of the test, also when `test.setTimeout()` or
  // `test.slow()` changes it halfway through.
  const startedAt = Date.now();
  const armTimer = (ms: number, resetClock = false) => {
    disarm();
    testInfo.timeout = ms;
    const effective = ms > 0 && Number.isFinite(ms) ? Math.round(ms) : 0;
    emitEvent({
      type: 'test_timeout',
      timeoutMs: effective,
      ...(resetClock ? { resetClock: true, retry: testInfo.retry } : {}),
    });
    if (ms > 0 && Number.isFinite(ms)) {
      const remaining = Math.max(0, startedAt + ms - Date.now());
      setTestDeadline(startedAt + ms);
      timer = setTimeout(() => {
        // Read now, before the abort rejects the call and it stops being pending.
        const err = inAfterEach
          ? new TestAbortedError(`Test timeout of ${ms}ms exceeded while running "afterEach" hook.`)
          : testTimeoutError(ms);
        timeoutError = err;
        // Stop the body for real: its page refuses further calls and whatever it is waiting
        // on (daemon call, waitForTimeout, poll) rejects now.
        timedOut = true;
        emitEvent({ type: 'test_teardown', timedOut: true });
        onTimeout(err);
        rejectTimeout?.(err);
      }, remaining);
    } else {
      setTestDeadline(null);
    }
  };

  const g = globalThis as Record<string, unknown>;
  g.__playrightSetActiveTestTimeout = (ms: number) => armTimer(ms, false);
  g.__playrightActiveTestInfo = testInfo;
  armTimer(timeoutMs, true);

  // One step per layer of each fixture, oldest override first: each layer receives what the
  // previous one handed to `use()` (or the built-in value for the first). Worker-scoped
  // fixtures are cached in `workerFixtures` across tests and torn down at worker exit.
  const steps: Array<{
    name: string;
    def: RegisteredFixture;
  }> = [];
  const pushLayers = (name: string) => {
    const layers: RegisteredFixture[] = [];
    for (let layer: RegisteredFixture | undefined = t.customFixtures[name]; layer; layer = layer.parent) {
      if (layer.isOption) break;
      if (layer.fn) layers.unshift(layer);
    }
    for (const def of layers) {
      steps.push({ name, def });
    }
  };
  keys.slice(0, optionPrefix).forEach(pushLayers);
  if (
    createBrowserFixtures &&
    (selected.needsBrowserContext || selected.needsRequest || selected.needsBrowser)
  ) {
    // Lazily materialize `effectiveUse`, `request`, and (only when requested) `page`/`context`.
    steps.push({
      name: '__browser',
      def: {
        scope: 'test',
        isOption: false,
        auto: false,
        deps: [],
        fn: async (fixtures: Record<string, unknown>, use: (v: unknown) => Promise<void>) => {
          const made = await createBrowserFixtures(fixtures);
          Object.assign(resolved, made);
          await use(undefined);
        },
      },
    });
  }
  keys.slice(optionPrefix).forEach(pushLayers);

  // When the timeout strikes during a fixture's setup the body never starts; the teardown of
  // the fixtures already set up must be able to use the page again.
  let setupLifted = false;
  const liftAfterInterruptedSetup = () => {
    if (setupLifted) return;
    setupLifted = true;
    liftTestAbort();
  };

  const invokeNext = async (): Promise<void> => {
    // A fixture that finishes its setup after the timeout must not start the body.
    if (timedOut) {
      liftAfterInterruptedSetup();
      return;
    }
    if (idx < steps.length) {
      const { name: k, def } = steps[idx++];
      if (def.scope === 'worker') {
        try {
          await workerFixtures.resolve(k, def, resolved, workerInfo, builtin);
          await invokeNext();
        } catch (err) {
          if (primaryError === null) primaryError = err;
        }
        return;
      }
      let used = false;
      let inner: Promise<void> | undefined;
      try {
        await def.fn!(
          resolved,
          async (val: unknown) => {
            if (used) throw new Error(`use() was called twice in fixture "${k}"`);
            used = true;
            resolved[k] = val;
            inner = invokeNext();
            await inner;
          },
          testInfo
        );
        // A synchronous setup may call use() without returning its promise.
        await inner;
      } catch (err) {
        if (!(err instanceof Error && err.message.startsWith('__PR_SKIP__:'))) {
          testInfo.errors.push(
            err instanceof Error
              ? { message: err.message, stack: err.stack }
              : { value: String(err), message: String(err) }
          );
        }
        if (primaryError === null) primaryError = err;
      }
      if (!used && primaryError === null) {
        primaryError = new Error(`use() was not called in fixture "${k}"`);
      }
      // A setup cut short by the timeout: the fixtures already set up tear down next.
      if (!used && timedOut) liftAfterInterruptedSetup();
      return;
    }

    let skippedByCondition = false;
    let expectedFail = Boolean(t.expectedFail);
    (globalThis as Record<string, unknown>).__playrightActiveTestExpectedFail = null;
    if (expectedFail) {
      testInfo.expectedStatus = 'failed';
      testInfo.annotations.push({ type: 'fail' });
    }
    const body = (async () => {
      for (const cond of t.skipConditions ?? []) {
        if (cond.fn(resolved)) {
          skippedByCondition = true;
          testInfo.annotations.push({
            type: cond.fixme ? 'fixme' : 'skip',
            ...(cond.reason ? { description: cond.reason } : {}),
          });
          throw new Error(`__PR_SKIP__:${cond.reason ?? ''}`);
        }
      }
      for (const cond of t.failConditions ?? []) {
        if (cond.fn(resolved)) {
          expectedFail = true;
          testInfo.expectedStatus = 'failed';
          testInfo.annotations.push({
            type: 'fail',
            ...(cond.reason ? { description: cond.reason } : {}),
          });
        }
      }
      for (const hook of t.beforeEachHooks) {
        await hook(resolved, testInfo);
      }
      await t.fn(resolved, testInfo);
    })();
    body.catch(error => {
      if (timedOut && workerFixtures.closing) console.log(String(error));
    });
    try {
      await Promise.race([body, timeoutRace]);
    } catch (err) {
      if (primaryError === null) primaryError = err;
    } finally {
      if (timedOut) {
        // Teardown may use the page again once the body has really stopped. A body that
        // swallows the abort and keeps going leaves its sessions refused instead.
        const stopped = await Promise.race([
          body.then(
            () => true,
            () => true
          ),
          plainDelay(250).then(() => false),
        ]);
        if (stopped) liftTestAbort();
        else endTestAbortScope();
      }
      const isExpectedFail =
        expectedFail || Boolean((globalThis as Record<string, unknown>).__playrightActiveTestExpectedFail);
      (globalThis as Record<string, unknown>).__playrightActiveTestExpectedFail = null;
      const isSkipped =
        primaryError instanceof Error && primaryError.message.startsWith('__PR_SKIP__:');
      const activeExpectCtx = (globalThis as Record<string, unknown>).__playrightExpectContext as
        | { softErrors?: Error[] }
        | null
        | undefined;
      const hasSoftErrors = Boolean(activeExpectCtx?.softErrors && activeExpectCtx.softErrors.length > 0);
      if (isExpectedFail && !isSkipped && !timedOut) {
        if (primaryError === null && !hasSoftErrors) {
          primaryError = new Error('Expected to fail, but passed.');
        } else {
          primaryError = null;
          if (activeExpectCtx?.softErrors) {
            activeExpectCtx.softErrors.length = 0;
          }
        }
      }
      if (primaryError !== null && !isSkipped) {
        const entry =
          primaryError instanceof Error
            ? { message: primaryError.message, stack: primaryError.stack }
            : { value: String(primaryError), message: String(primaryError) };
        if (!testInfo.errors.some((e) => e.message === entry.message)) {
          testInfo.errors.push(entry);
        }
      }
      testInfo.duration = Math.max(1, Date.now() - startedAt);
      testInfo.status = timedOut
        ? 'timedOut'
        : primaryError === null
          ? 'passed'
          : isSkipped
            ? 'skipped'
            : 'failed';
      if (!skippedByCondition) {
        for (const hook of t.afterEachHooks) {
          inAfterEach = true;
          try {
            const running = Promise.resolve(hook(resolved, testInfo));
            // When the body already timed out, teardown has its own outer budget.
            if (timedOut) await running;
            else await Promise.race([running, timeoutRace]);
          } catch (hookErr) {
            testInfo.errors.push(
              hookErr instanceof Error
                ? { message: hookErr.message, stack: hookErr.stack }
                : { value: String(hookErr), message: String(hookErr) }
            );
            if (primaryError === null || (primaryError instanceof Error && primaryError.message.startsWith('__PR_SKIP__:'))) {
              primaryError = hookErr instanceof Error && !timedOut
                ? new Error(String(hookErr), { cause: hookErr })
                : hookErr;
              testInfo.status = timedOut ? 'timedOut' : 'failed';
            }
          } finally {
            inAfterEach = false;
          }
        }
      }
    }
  };

  // `chain` never rejects: every failure is captured in `primaryError`.
  const chain = runInApiCallScope(() => invokeNext());
  try {
    const timeoutFired = timeoutRace.then(
      () => false,
      () => true
    );
    const hitTimeout = await Promise.race([chain.then(() => false), timeoutFired]);
    if (hitTimeout) {
      if (primaryError === null || (primaryError instanceof Error && primaryError.message.startsWith('__PR_SKIP__:'))) {
        primaryError = timeoutError ?? testTimeoutError(testInfo.timeout);
      }
      // afterEach hooks and fixture teardowns still run, awaited, on their own bounded
      // budget, so they neither get cut off nor overlap the next test.
      const teardownBudget = Math.min(Math.max(testInfo.timeout, 1000), 10000);
      const finished = await Promise.race([
        chain.then(() => true),
        plainDelay(teardownBudget).then(() => false),
      ]);
      if (!finished) {
        console.error(
          `[playright] teardown of "${t.title}" did not finish within ${teardownBudget}ms after its timeout`
        );
        // What is left of it must not reach the daemon while the next test runs.
        onTimeout(isTestAbortedError(primaryError) ? (primaryError as TestAbortedError) : new TestAbortedError('Teardown abandoned.'));
      }
    }
  } finally {
    disarm();
    setTestDeadline(null);
    if (!timedOut) emitEvent({ type: 'test_teardown' });
    endTestAbortScope();
    delete g.__playrightSetActiveTestTimeout;
    delete g.__playrightActiveTestInfo;
  }

  if (primaryError !== null) {
    throw primaryError;
  }
}

/**
 * Global setup / teardown process: runs the setup module, reports the environment variables it
 * set (so test workers inherit them), then waits for a line on stdin before running teardown.
 */
async function runGlobalHooks(
  hooks: { setup?: string | string[] | null; teardown?: string | string[] | null },
  config: PlayRightConfig
): Promise<void> {
  const loadDefault = async (file: string) => {
    const mod = await import(pathToFileURL(path.resolve(file)).href);
    const fn = (mod.default ?? mod) as unknown;
    if (typeof fn !== 'function') {
      throw new Error(`${file} must export a default function`);
    }
    return fn as (config: PlayRightConfig) => unknown;
  };
  const toList = (val: string | string[] | null | undefined): string[] =>
    !val ? [] : Array.isArray(val) ? val : [val];

  const envBefore = { ...process.env };
  const returnedTeardowns: Array<() => unknown> = [];
  const runReturnedTeardowns = async () => {
    let firstErr: unknown = null;
    for (let i = returnedTeardowns.length - 1; i >= 0; i--) {
      try {
        await returnedTeardowns[i]();
      } catch (err) {
        if (firstErr === null) firstErr = err;
      }
    }
    returnedTeardowns.length = 0;
    return firstErr;
  };

  try {
    for (const file of toList(hooks.setup)) {
      const res = await (await loadDefault(file))(config);
      if (typeof res === 'function') {
        returnedTeardowns.push(res as () => unknown);
      }
    }
  } catch (setupErr) {
    await runReturnedTeardowns();
    throw setupErr;
  }

  const envDelta: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined && envBefore[key] !== value) envDelta[key] = value;
  }
  // On a line of its own, whatever the setup left unterminated on stdout.
  process.stdout.write(`\n__PR_GLOBAL_READY__:${JSON.stringify({ env: envDelta })}\n`);

  await new Promise<void>((resolve) => {
    process.stdin.once('data', () => resolve());
    process.stdin.once('end', () => resolve());
    process.stdin.resume();
  });

  let firstErr = await runReturnedTeardowns();
  for (const file of toList(hooks.teardown)) {
    try {
      await (await loadDefault(file))(config);
    } catch (err) {
      if (firstErr === null) firstErr = err;
    }
  }
  if (firstErr !== null) throw firstErr;
}

function toRegexList(val: RegExp | RegExp[] | string | null | undefined): RegExp[] {
  if (!val) return [];
  if (typeof val === 'string') return [new RegExp(val)];
  return Array.isArray(val) ? val : [val];
}

/** The tests of a loaded spec file that this job runs: `.only`, `--grep`, `--grep-invert`, `file:line`, `--last-failed`. */
function projectConfig(job: WorkerJob, config: PlayRightConfig) {
  if (job.projectIndex !== undefined) return config.projects?.[job.projectIndex];
  const name = job.matrixCell?.baseProject ?? job.projectName;
  return name ? config.projects?.find(p => p.name === name) : undefined;
}

function selectTests(
  job: WorkerJob,
  config: PlayRightConfig,
  reg: SuiteRegistry,
  absFile: string,
  rawFile: string
): RegisteredTest[] {
  const projectCfg = projectConfig(job, config);
  const grepList = job.grep
    ? [new RegExp(job.grep)]
    : toRegexList(projectCfg?.grep ?? config.grep);
  const grepInvertList = job.grepInvert
    ? [new RegExp(job.grepInvert)]
    : toRegexList(projectCfg?.grepInvert ?? config.grepInvert);
  const rawLineFilter = job.lineFilters?.[absFile] ?? job.lineFilters?.[rawFile] ?? job.lineFilter;
  const lineFiltersList: number[] | null =
    typeof rawLineFilter === 'number'
      ? [rawLineFilter]
      : Array.isArray(rawLineFilter) && rawLineFilter.length > 0
        ? rawLineFilter
        : null;
  const hasOnly = reg.tests.some((t) => t.only);
  const excluded = (job.excludeTests ?? []).filter((e) => e.file === absFile);
  const included = job.includeTests && job.includeTests.length > 0 ? job.includeTests : null;
  const onlyIds = job.onlyTestIds && job.onlyTestIds.length > 0 ? new Set(job.onlyTestIds) : null;
  return reg.tests.filter((t) => {
    if (hasOnly && !t.only) return false;
    if (onlyIds && !onlyIds.has(t.id)) return false;
    if (
      excluded.some(
        (e) =>
          e.line === t.line &&
          e.titlePath.length === t.titlePath.length &&
          e.titlePath.every((part, i) => part === t.titlePath[i])
      )
    ) {
      return false;
    }
    if (
      included &&
      !included.some(
        (inc) =>
          path.resolve(inc.file) === absFile &&
          inc.titlePath.length === t.titlePath.length &&
          inc.titlePath.every((part, i) => part === t.titlePath[i])
      )
    ) {
      return false;
    }
    const fullTitle = t.titlePath.join(' ');
    const haystack = t.tags.length > 0 ? `${fullTitle} ${t.tags.join(' ')}` : fullTitle;
    const matchesPattern = (re: RegExp) => {
      re.lastIndex = 0;
      if (re.test(fullTitle)) return true;
      if (t.tags.length > 0) {
        re.lastIndex = 0;
        return re.test(haystack);
      }
      return false;
    };
    if (grepList.length > 0 && !grepList.some(matchesPattern)) return false;
    if (grepInvertList.length > 0 && grepInvertList.some(matchesPattern)) return false;
    if (lineFiltersList !== null) {
      const exactHit = lineFiltersList.includes(t.line);
      const describeHit = t.describeLines?.some((dl) => lineFiltersList.includes(dl)) ?? false;
      if (!exactHit && !describeHit) return false;
    }
    return true;
  });
}

/**
 * Prints, for each spec file of the job, how many of its tests the filters select. A file
 * that cannot load counts as selected: running it is what reports the error.
 */
async function collectTests(job: WorkerJob, config: PlayRightConfig): Promise<void> {
  // A spec that rejects at import fails when it runs; it must not discard the other files.
  process.on('unhandledRejection', () => {});
  const counts: Record<string, number> = {};
  const listed: Array<{ file: string; line: number; title: string; titlePath: string[]; projectName: string }> = [];
  const units: Array<{ file: string; testIds: number[] }> = [];
  const projectCfg = projectConfig(job, config);
  const fullyParallel = projectCfg?.fullyParallel ?? config.fullyParallel ?? false;
  let loadErrors = 0;
  for (const file of job.specFiles) {
    const absFile = path.resolve(file);
    const reg = resetRegistry(absFile);
    try {
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
      const errors = validateFixtureSignatures(reg);
      if (errors.length) throw new Error(errors.join('\n'));
      const selected = selectTests(job, config, reg, absFile, file);
      counts[file] = selected.length;
      if (job.listOnly) {
        for (const t of selected) {
          listed.push({
            file: absFile,
            line: t.line,
            title: t.title,
            titlePath: t.titlePath,
            projectName: job.projectName ?? '',
          });
        }
      }
      if (job.collectUnits) {
        if (
          (job.forbidOnly || config.forbidOnly) &&
          (reg.hasOnly || reg.tests.some((t) => t.only))
        ) {
          units.push({ file, testIds: [] });
        } else if (selected.length > 0) {
          const groupByScope = new Map<number, { file: string; testIds: number[] }>();
          for (const t of selected) {
            const isParallel =
              t.serialScopeId === undefined &&
              (t.mode === 'parallel' || (t.mode === undefined && fullyParallel));
            if (isParallel) {
              units.push({ file, testIds: [t.id] });
            } else {
              const scopeKey = t.serialScopeId ?? t.modeScopeId ?? 1;
              let group = groupByScope.get(scopeKey);
              if (!group) {
                group = { file, testIds: [] };
                groupByScope.set(scopeKey, group);
                units.push(group);
              }
              group.testIds.push(t.id);
            }
          }
        }
      }
    } catch (err) {
      if (job.listOnly) {
        const msg = err instanceof Error ? (err.stack ?? err.message) : String(err);
        process.stderr.write(`Error loading ${file}:\n${msg}\n`);
        loadErrors++;
      }
      counts[file] = 1;
      if (job.collectUnits) {
        units.push({ file, testIds: [] });
      }
    }
  }
  if (job.listOnly && loadErrors > 0) {
    throw new Error(`${loadErrors} test file(s) failed to load`);
  }
  const writeStdoutChunk = (chunk: string) =>
    new Promise<void>((resolve, reject) => {
      process.stdout.write(chunk, (err) => (err ? reject(err) : resolve()));
    });
  if (job.listOnly) {
    await writeStdoutChunk(`\n__PR_COLLECT_TESTS__:${JSON.stringify(listed)}\n`);
  }
  if (job.collectUnits) {
    await writeStdoutChunk(`\n__PR_COLLECT_UNITS__:${JSON.stringify(units)}\n`);
  }
  await writeStdoutChunk(`\n__PR_COLLECT__:${JSON.stringify(counts)}\n`);
}

// For a single managed server, supply its origin or resolve a matching port-0
// placeholder. Keep explicit remote URLs and paths at every precedence level.
function resolveBaseURL(baseURL: string | undefined, origin: string): string {
  if (baseURL === undefined) return origin;
  const placeholder = origin.replace(/:\d+$/, ':0');
  if (!baseURL.startsWith(placeholder)) return baseURL;
  const suffix = baseURL.slice(placeholder.length);
  return !suffix || /^[/?#]/.test(suffix) ? origin + suffix : baseURL;
}

type ScopedResources = {
  builtins: {
    browser: Browser;
    playwright: {
      request: { newContext: (o?: APIRequestNewContextOptions) => Promise<APIRequestContextImpl> };
      selectors: typeof selectors;
    };
  };
  dispose(): Promise<void>;
};

interface WorkerRuntime {
  persistent: boolean;
  socketPath: string | null;
  client: DaemonSocketClient | null;
  warmedEngines: Set<string>;
  warnedWebkitLocale: boolean;
  configCache: Map<string, PlayRightConfig>;
  importSeq: number;
  scopeKey: string | null;
  workerFixtures: WorkerFixtures | null;
  workerResources: Map<number, ScopedResources>;
  lastTeardownTimeoutMs: number;
  rejectHook?: (error: unknown) => void;
}

function createWorkerRuntime(persistent: boolean): WorkerRuntime {
  return {
    persistent,
    socketPath: null,
    client: null,
    warmedEngines: new Set<string>(),
    warnedWebkitLocale: false,
    configCache: new Map<string, PlayRightConfig>(),
    importSeq: 0,
    scopeKey: null,
    workerFixtures: null,
    workerResources: new Map(),
    lastTeardownTimeoutMs: 30_000,
  };
}

function createScopedResources(args: {
  client: DaemonSocketClient;
  socketPath: string;
  engine: EngineName;
  engineError?: Error | null;
  configDir: string;
  use: PlayRightUseOptions;
  runtime: WorkerRuntime;
  warmupTimeoutMs: number;
}): ScopedResources {
  const { client, socketPath, engine, engineError, configDir, use, runtime, warmupTimeoutMs } = args;
  const requests: APIRequestContextImpl[] = [];
  const newContext = async (o: APIRequestNewContextOptions = {}) => {
    const jar = new CookieJar();
    const state = await loadStorageState(
      ('storageState' in o ? o.storageState : use.storageState) as string | StorageStateLike | undefined,
      configDir
    );
    jar.add(state?.cookies);
    const rc = new APIRequestContextImpl({
      baseURL: 'baseURL' in o ? o.baseURL : use.baseURL,
      extraHTTPHeaders: 'extraHTTPHeaders' in o ? o.extraHTTPHeaders : use.extraHTTPHeaders,
      ignoreHTTPSErrors: 'ignoreHTTPSErrors' in o ? o.ignoreHTTPSErrors : use.ignoreHTTPSErrors,
      cookies: jarCookieStore(jar),
      timeout: o.timeout,
    });
    requests.push(rc);
    return rc;
  };
  const contexts: BrowserContextImpl[] = [];
  const sessions: BrowserCDPSessionImpl[] = [];
  const tracing = { active: false };
  const browser = makeBrowser({
    client,
    socketPath,
    engine,
    configDir,
    baseUse: () => use,
    mainContext: () => null,
    extraContexts: contexts,
    browserCdpSessions: sessions,
    browserTracingState: tracing,
    engineError,
    ensureWarmed: (targetEngine = engine) =>
      ensureEngineWarmed(runtime, socketPath, targetEngine, warmupTimeoutMs),
  });
  return {
    builtins: { browser, playwright: { request: { newContext }, selectors } },
    async dispose() {
      if (tracing.active) {
        await client
          .send('default', 'browser_stop_tracing', { engine }, { privileged: true })
          .catch(() => undefined);
      }
      for (const session of sessions) await session.detach().catch(() => undefined);
      await closeContexts(contexts);
      for (const request of requests) await request.dispose();
    },
  };
}

async function ensureRuntimeClient(
  runtime: WorkerRuntime,
  socketPath: string
): Promise<DaemonSocketClient> {
  if (runtime.client && runtime.socketPath === socketPath) {
    await runtime.client.connect();
    return runtime.client;
  }
  runtime.client?.close();
  const client = new DaemonSocketClient(socketPath);
  await client.connect();
  runtime.client = client;
  runtime.socketPath = socketPath;
  return client;
}

async function teardownWorkerScope(runtime: WorkerRuntime): Promise<Error | null> {
  const wf = runtime.workerFixtures;
  const hasWork = Boolean((wf && wf.hasInstances()) || runtime.workerResources.size > 0);
  if (!hasWork) {
    runtime.workerFixtures = null;
    runtime.scopeKey = null;
    return null;
  }
  const timeoutMs = runtime.lastTeardownTimeoutMs || 30_000;
  emitEvent({ type: 'worker_teardown', timeoutMs });
  let teardownErr: Error | null = null;
  try {
    if (wf) {
      await wf.close(timeoutMs);
    }
  } catch (err) {
    teardownErr = err instanceof Error ? err : new Error(String(err));
  } finally {
    for (const resources of runtime.workerResources.values()) {
      await resources.dispose().catch(() => undefined);
    }
    runtime.workerResources.clear();
    runtime.workerFixtures = null;
    runtime.scopeKey = null;
    emitEvent({ type: 'worker_teardown', timeoutMs: 0 });
  }
  return teardownErr;
}

async function waitForFailureDecision(
  readFailureDecision?: () => Promise<boolean>
): Promise<boolean> {
  if (readFailureDecision) {
    return await readFailureDecision();
  }
  process.stdin.resume();
  const [decision] = await once(process.stdin, 'data');
  process.stdin.pause();
  return decision[0] === 1;
}

async function ensureEngineWarmed(
  runtime: WorkerRuntime,
  socketPath: string,
  engine: EngineName,
  testTimeoutMs: number
): Promise<void> {
  if (runtime.warmedEngines.has(engine)) return;
  // A cold engine can take long to start, so the warm-up has its own generous bound,
  // not the test's. A daemon that stalls does not hang the worker: the test goes on,
  // its own lease fails through the test timeout and its retries, and the next test
  // tries the warm-up again.
  const warmBoundMs = Math.max(testTimeoutMs, WARMUP_MIN_BOUND_MS);
  emitEvent({ type: 'test_timeout', timeoutMs: warmBoundMs, resetClock: true });
  const warmClient = new DaemonSocketClient(socketPath);
  try {
    const outcome = await warmEngine(warmClient, engine, warmBoundMs);
    if (outcome === 'ready') {
      runtime.warmedEngines.add(engine);
    } else if (outcome === 'stalled') {
      console.error(
        `[playright] the daemon did not answer the ${engine} warm-up within ${warmBoundMs}ms`
      );
    }
  } finally {
    warmClient.close();
  }
  emitEvent({ type: 'test_timeout', timeoutMs: 0 });
}

const workerRequire = createRequire(import.meta.url);

/**
 * Evicts a spec file (both logical and realpath keys) from Bun's unified ESM/CJS module
 * registry so a persistent worker re-executes the spec fresh on subsequent jobs while
 * keeping shared imported fixture modules cached. Node.js uses the `?t=...` query string.
 */
function evictSpecModuleCache(absFile: string): void {
  const candidates = new Set<string>([absFile]);
  try {
    candidates.add(fsSync.realpathSync(absFile));
  } catch {
    // Ignore if missing; `import()` will report the load error cleanly.
  }
  const loader = (globalThis as { Loader?: { registry?: Map<string, unknown> } }).Loader;
  for (const key of candidates) {
    try {
      delete workerRequire.cache[key];
    } catch {
      // Ignore
    }
    try {
      loader?.registry?.delete(key);
    } catch {
      // Ignore
    }
  }
}

async function executeJob(
  job: WorkerJob,
  runtime: WorkerRuntime,
  readFailureDecision?: () => Promise<boolean>
): Promise<{ hadFailure: boolean }> {
  let hadFailure = false;
  // As Playwright sets them for the worker process.
  process.env.TEST_WORKER_INDEX = String(job.workerIndex ?? 0);
  process.env.TEST_PARALLEL_INDEX = String(job.parallelIndex ?? 0);
  if (job.matrixCell) {
    process.env.PLAYRIGHT_MATRIX_CELL = job.matrixCell.id;
    process.env.PLAYRIGHT_MATRIX_VIEWPORT = job.matrixCell.viewport;
    process.env.PLAYRIGHT_MATRIX_THEME = job.matrixCell.theme;
    process.env.PLAYRIGHT_MATRIX_ENGINE = job.matrixCell.engine;
  } else if (runtime.persistent) {
    delete process.env.PLAYRIGHT_MATRIX_CELL;
    delete process.env.PLAYRIGHT_MATRIX_VIEWPORT;
    delete process.env.PLAYRIGHT_MATRIX_THEME;
    delete process.env.PLAYRIGHT_MATRIX_ENGINE;
  }
  const matrixUse = matrixCellUseOverrides(job.matrixCell);

  let config: PlayRightConfig = {};
  if (job.configPath) {
    const cachedCfg = runtime.persistent ? runtime.configCache.get(job.configPath) : undefined;
    if (cachedCfg) {
      config = { ...cachedCfg };
    } else {
      const mod = await import(pathToFileURL(job.configPath).href);
      const loadedCfg = (mod.default ?? mod) as PlayRightConfig;
      if (runtime.persistent) runtime.configCache.set(job.configPath, loadedCfg);
      config = { ...loadedCfg };
    }
  }
  if (job.metadata) {
    config = {
      ...config,
      metadata: { ...(config.metadata ?? {}), ...job.metadata },
    };
  } else if (config.metadata === undefined) {
    config = { ...config, metadata: {} };
  }

  const origins = job.webServerOrigins;
  const serverOrigin = origins?.length === 1 ? origins[0] : null;
  if (origins?.some(Boolean) && config.webServer) {
    const servers = Array.isArray(config.webServer) ? config.webServer : [config.webServer];
    const resolved = servers.map((server, i) => {
      const origin = origins[i];
      return origin ? { ...server, url: resolveBaseURL(server.url, origin) } : server;
    });
    config = { ...config, webServer: Array.isArray(config.webServer) ? resolved : resolved[0] };
  }
  if (serverOrigin) {
    config = {
      ...config,
      use: { ...config.use, baseURL: resolveBaseURL(config.use?.baseURL, serverOrigin) },
      projects: config.projects?.map(p => p.use?.baseURL
        ? { ...p, use: { ...p.use, baseURL: resolveBaseURL(p.use.baseURL, serverOrigin) } }
        : p),
    };
    if (job.projectUse?.baseURL) {
      job.projectUse.baseURL = resolveBaseURL(job.projectUse.baseURL, serverOrigin);
    }
  } else if (!config.use?.baseURL && config.webServer && !Array.isArray(config.webServer)) {
    // Playwright derives default `baseURL = http://localhost:<port>` when `webServer.port` is set (#214).
    const port = config.webServer.port;
    if (typeof port === 'number' && port > 0) {
      config = {
        ...config,
        use: { ...config.use, baseURL: `http://localhost:${port}` },
      };
    }
  }

  if (job.globalHooks) {
    await runGlobalHooks(job.globalHooks, config);
    return { hadFailure: false };
  }

  if (job.collectOnly) {
    await collectTests(job, config);
    return { hadFailure: false };
  }

  const client = await ensureRuntimeClient(runtime, job.socketPath);
  const fileConfigDir = job.configPath ? path.dirname(job.configPath) : process.cwd();
  const activeProjectCfg = projectConfig(job, config);
  const teardownTimeoutMs =
    job.timeoutMs ?? job.projectTimeoutMs ?? activeProjectCfg?.timeout ?? config.timeout ?? 30_000;
  runtime.lastTeardownTimeoutMs = teardownTimeoutMs;

  const scopeKey = `${job.socketPath}::${job.configPath ?? ''}::${job.projectIndex ?? ''}::${job.projectName ?? ''}::${job.engineOverride ?? ''}::${job.matrixCell?.id ?? ''}`;
  let scopeTeardownError: Error | null = null;
  if (runtime.workerFixtures && runtime.scopeKey !== scopeKey) {
    scopeTeardownError = await teardownWorkerScope(runtime);
    if (scopeTeardownError) {
      hadFailure = true;
      emitEvent({
        type: 'worker_teardown_error',
        error: scopeTeardownError.stack ?? scopeTeardownError.message,
      });
    }
  }
  if (!runtime.workerFixtures) {
    runtime.scopeKey = scopeKey;
    runtime.workerFixtures = new WorkerFixtures(
      job.workerIndex ?? 0,
      job.workerIndexStride ?? 1,
      (info) => {
        let resources = runtime.workerResources.get(info.workerIndex);
        if (!resources) {
          resources = createScopedResources({
            client,
            socketPath: job.socketPath,
            engine: resolveEngine(job.engineOverride ?? job.matrixCell?.engine, info.project.use),
            configDir: fileConfigDir,
            use: info.project.use,
            runtime,
            warmupTimeoutMs: teardownTimeoutMs,
          });
          runtime.workerResources.set(info.workerIndex, resources);
        }
        return resources.builtins;
      }
    );
  }
  const workerFixtures = runtime.workerFixtures;

  const loadedSuites: Array<{ absFile: string; rawFile: string; reg: SuiteRegistry }> = [];
  for (const file of job.specFiles) {
    const absFile = path.resolve(file);
    // Always import each spec file fresh per job (unique monotonic bust query) so
    // module-level state resets cleanly across retries / `--repeat-each` / persistent jobs,
    // while shared fixture modules imported by specs remain cached in ESM module graph.
    const reg = resetRegistry(absFile);
    try {
      evictSpecModuleCache(absFile);
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}-${++runtime.importSeq}`);
    } catch (loadErr) {
      hadFailure = true;
      // A file that cannot load fails on its own; the other files still run.
      let engine: EngineName = 'chromium';
      try {
        engine = resolveEngine(
          job.engineOverride ?? job.matrixCell?.engine,
          job.projectUse ?? config.use
        );
      } catch {
        engine = 'chromium';
      }
      emitEvent({
        type: 'test_result',
        file: absFile,
        line: 0,
        title: `${path.relative(process.cwd(), absFile)}: failed to load`,
        titlePath: [],
        projectName: job.projectName ?? '',
        engine,
        status: 'failed',
        durationMs: 0,
        errorMessage:
          loadErr instanceof Error ? (loadErr.stack ?? loadErr.message) : String(loadErr),
        telemetryEvents: [],
      });
      emitEvent({ type: 'file_done', file });
      continue;
    }
    const errors = validateFixtureSignatures(reg);
    if (errors.length) {
      hadFailure = true;
      emitEvent({ type: 'collection_error', message: errors.join('\n') });
      emitEvent({ type: 'file_done', file });
      continue;
    }
    if ((job.forbidOnly || config.forbidOnly) && (reg.hasOnly || reg.tests.some((t) => t.only))) {
      throw new Error(
        `forbidOnly is enabled in configuration, but test.only / describe.only was found in ${absFile}`
      );
    }
    loadedSuites.push({ absFile, rawFile: file, reg });
    // Should the worker die before its first test, the coordinator blames the first file
    // that had not loaded.
    emitEvent({ type: 'file_loaded', file });
  }

  for (const [suiteIndex, { absFile, rawFile: file, reg }] of loadedSuites.entries()) {
    const selected = selectTests(job, config, reg, absFile, file);

    if (selected.length === 0) {
      emitEvent({ type: 'file_done', file });
      continue;
    }

    // Worker-scope fixtures handed to `beforeAll` / `afterAll`: `request`, `playwright`,
    // `browserName`, `baseURL` (project `use` over config `use`, as for tests).
    const fileUse: PlayRightUseOptions = {
      ...(config.use ?? {}),
      ...(job.projectUse ?? {}),
      ...matrixUse,
    };
    let fileEngine: EngineName = 'chromium';
    let fileEngineErr: Error | null = null;
    try {
      fileEngine = resolveEngine(job.engineOverride ?? job.matrixCell?.engine, fileUse);
    } catch (err) {
      fileEngineErr = err instanceof Error ? err : new Error(String(err));
    }
    const hookResources = createScopedResources({
      client,
      socketPath: job.socketPath,
      engine: fileEngine,
      engineError: fileEngineErr,
      configDir: fileConfigDir,
      use: fileUse,
      runtime,
      warmupTimeoutMs: teardownTimeoutMs,
    });
    // The hooks' `request`, made on first use so that a hook that does not ask for it cannot
    // fail on it (e.g. a `storageState` file a setup has yet to write).
    let hookRequest: APIRequestContextImpl | null = null;
    const hookFixtures: Record<string, unknown> = {
      ...hookResources.builtins,
      browserName: fileEngine,
      baseURL: fileUse.baseURL,
      storageState: fileUse.storageState,
      extraHTTPHeaders: fileUse.extraHTTPHeaders,
      ignoreHTTPSErrors: fileUse.ignoreHTTPSErrors,
      viewport: fileUse.viewport,
      deviceScaleFactor: fileUse.deviceScaleFactor,
      locale: fileUse.locale,
      timezoneId: fileUse.timezoneId,
      colorScheme: fileUse.colorScheme,
      reducedMotion: fileUse.reducedMotion,
      forcedColors: fileUse.forcedColors,
      contrast: fileUse.contrast,
      offline: fileUse.offline,
      geolocation: fileUse.geolocation,
      userAgent: fileUse.userAgent,
      isMobile: fileUse.isMobile,
      hasTouch: fileUse.hasTouch,
      httpCredentials: fileUse.httpCredentials,
      permissions: fileUse.permissions,
      acceptDownloads: fileUse.acceptDownloads,
      proxy: fileUse.proxy,
      recordHar: fileUse.recordHar,
    };
    const workerInfo: WorkerInfo = {
      project: { name: job.projectName ?? '', use: { ...fileUse } },
      ...(job.matrixCell ? { matrixCell: { ...job.matrixCell } } : {}),
      workerIndex: job.workerIndex ?? 0,
      parallelIndex: job.parallelIndex ?? 0,
      config,
    };
    const activeScopes: TestScopeHooks[] = [];
    const scopeCustomFixtures = new Map<number, Record<string, RegisteredFixture>>();
    const failedScopeErrors = new Map<number, unknown>();

    let hookRetry = 0;
    let hookUse = fileUse;
    // `beforeAll` / `afterAll` run on their own budget, the test timeout, as in Playwright. A hook
    // that outlasts it fails with a clear error; one that blocks the event loop is killed by the
    // coordinator's watchdog, which is armed for the hook whether a test is in flight or not.
    const runHook = async (
      h: (fixtures: Record<string, unknown>, info: WorkerInfo) => Promise<void> | void,
      kind: 'beforeAll' | 'afterAll',
      hookTimeoutMs: number,
      customDefs?: Record<string, RegisteredFixture>
    ): Promise<void> => {
      const hookInfo = { ...workerInfo, retry: hookRetry };
      const controller = new AbortController();
      const hookAbort = controller.signal;
      const started = Date.now();
      const globals = globalThis as Record<string, unknown>;
      const previousSetter = globals.__playrightSetActiveTestTimeout;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const interrupted = new Promise<Error>((interrupt) => {
        runtime.rejectHook = (reason) => {
          const match = errorLocationInSpec(reason, absFile)?.match(/:(\d+):(\d+)$/);
          interrupt(
            hookDiagnostic(
              String(reason),
              match
                ? { file: absFile, line: Number(match[1]), column: Number(match[2]) }
                : hookLocation(h)
            )
          );
        };
        const arm = (ms: number) => {
          if (hookAbort.aborted) return;
          if (timer) clearTimeout(timer);
          const bounded = ms > 0 && Number.isFinite(ms);
          emitEvent({
            type: 'test_timeout',
            timeoutMs: bounded ? ms : 0,
            resetClock: true,
            retry: hookRetry,
          });
          if (!bounded) return;
          const remaining = Math.max(0, ms - (Date.now() - started));
          timer = setTimeout(() => {
            interrupt(hookDiagnostic(`"${kind}" hook timeout of ${ms}ms exceeded.`, hookLocation(h)));
          }, remaining);
        };
        globals.__playrightSetActiveTestTimeout = arm;
        arm(hookTimeoutMs);
      });
      try {
        const running = (async () => {
          const wanted = fixtureParamNames(h);
          const baseHookFixtures: Record<string, unknown> = { ...hookFixtures };
          // Resolve any custom fixtures & option fixtures requested by `beforeAll`/`afterAll` (#218).
          const layers: Array<{ name: string; def: RegisteredFixture }> = [];
          let needsRequest = wanted === null || wanted.includes('request');
          let needsBrowser = wanted === null || wanted.includes('browser');
          if (customDefs && Object.keys(customDefs).length > 0) {
            // Seed option fixtures (`isOption: true`) from `hookUse` or option defaults.
            for (const [name, def] of Object.entries(customDefs)) {
              if (def.isOption) {
                baseHookFixtures[name] =
                  name in hookUse
                    ? (hookUse as Record<string, unknown>)[name]
                    : def.optionDefault;
              }
            }
            const runnable = Object.keys(customDefs).filter((k) => !customDefs[k].isOption);
            const roots =
              wanted === null ? runnable : runnable.filter((k) => wanted.includes(k));
            const ordered: string[] = [];
            const visited = new Set<string>();
            const visit = (name: string) => {
              if (visited.has(name) || !customDefs[name] || customDefs[name].isOption) return;
              visited.add(name);
              for (let layer: RegisteredFixture | undefined = customDefs[name]; layer; layer = layer.parent) {
                const deps = layer.deps ?? runnable;
                if (layer.deps === null || deps.includes('request')) needsRequest = true;
                if (layer.deps === null || deps.includes('browser')) needsBrowser = true;
                for (const dep of deps) {
                  if (dep !== name) visit(dep);
                }
              }
              ordered.push(name);
            };
            for (const k of runnable) {
              if (customDefs[k].auto && customDefs[k].scope === 'worker') visit(k);
            }
            for (const k of runnable) {
              if (customDefs[k].auto === 'all-hooks-included') visit(k);
            }
            for (const r of roots) visit(r);
            for (const name of ordered) {
              const chain: RegisteredFixture[] = [];
              for (let layer: RegisteredFixture | undefined = customDefs[name]; layer; layer = layer.parent) {
                chain.push(layer);
              }
              chain.reverse();
              for (const layer of chain) {
                if (layer.isOption) {
                  baseHookFixtures[name] =
                    name in hookUse
                      ? (hookUse as Record<string, unknown>)[name]
                      : layer.optionDefault;
                } else if (layer.fn) {
                  layers.push({ name, def: layer });
                }
              }
            }
          }
          if (needsBrowser) {
            const hookEngine = resolveEngine(
              job.engineOverride ?? job.matrixCell?.engine,
              hookUse
            );
            if (!getCachedBrowserVersion(hookEngine)) {
              await ensureEngineWarmed(runtime, job.socketPath, hookEngine, hookTimeoutMs);
            }
          }
          if (!hookRequest && needsRequest) {
            hookRequest = await hookResources.builtins.playwright.request.newContext();
          }
          baseHookFixtures.request = hookRequest ?? undefined;

          const prevAttr = getTestIdAttribute();
          const appliedFileAttr = fileUse.testIdAttribute;
          if (appliedFileAttr) {
            selectors.setTestIdAttribute(appliedFileAttr);
          }
          const aborted = new Promise<void>((resolve) => {
            if (hookAbort.aborted) resolve();
            else hookAbort.addEventListener('abort', () => resolve(), { once: true });
          });
          const invokeLayer = async (idx: number): Promise<void> => {
            if (hookAbort.aborted) return;
            if (idx >= layers.length) {
              // Release test-scoped fixtures on timeout. A worker fixture may
              // reject a value awaited by a timed-out hook during shutdown.
              const body = Promise.resolve(h(baseHookFixtures, hookInfo));
              body.catch((error) => {
                if (hookAbort.aborted && workerFixtures.closing) console.log(String(error));
              });
              await Promise.race([body, aborted]);
              return;
            }
            const { name, def } = layers[idx];
            if (def.scope === 'worker') {
              await workerFixtures.resolve(name, def, baseHookFixtures, workerInfo, hookFixtures);
              await invokeLayer(idx + 1);
              return;
            }
            let inner: Promise<void> | undefined;
            let innerError: unknown;
            await def.fn!(
              baseHookFixtures,
              async (value: unknown) => {
                if (inner) throw new Error(`use() was called twice in fixture "${name}"`);
                baseHookFixtures[name] = value;
                inner = invokeLayer(idx + 1).catch((error) => {
                  innerError = error;
                });
                await inner;
              },
              hookInfo as unknown as TestInfo
            );
            if (!inner) throw new Error(`use() was not called in fixture "${name}"`);
            await inner;
            if (innerError !== undefined) throw innerError;
          };
          try {
            await invokeLayer(0);
          } finally {
            if (appliedFileAttr && getTestIdAttribute() === appliedFileAttr) {
              selectors.setTestIdAttribute(prevAttr);
            }
          }
        })();
        const interruption = await Promise.race([running, interrupted]);
        if (interruption) {
          // Release hook-local use() calls and drain their teardown before
          // advancing scopes or closing worker fixtures. Bound this wait
          // even if an interrupted fixture never reaches use().
          if (timer) clearTimeout(timer);
          controller.abort();
          const budget = Math.min(Math.max(hookTimeoutMs, 1000), 10_000);
          emitEvent({ type: 'test_timeout', timeoutMs: budget, resetClock: true, retry: hookRetry });
          const expired = new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(new Error(`Fixture teardown exceeded ${budget}ms`)), budget);
          });
          try {
            await Promise.race([running, expired]);
          } catch (cleanupError) {
            interruption.message += `\n${String(cleanupError)}`;
          }
          throw interruption;
        }
      } finally {
        runtime.rejectHook = undefined;
        if (timer) clearTimeout(timer);
        if (previousSetter === undefined) delete globals.__playrightSetActiveTestTimeout;
        else globals.__playrightSetActiveTestTimeout = previousSetter;
        controller.abort();
        emitEvent({ type: 'test_timeout', timeoutMs: 0 });
      }
    };

      // Close the scopes while their last test is still in flight. A teardown
      // failure belongs to that test, but must not prevent the remaining cleanup.
      const closeScopesDownTo = async (targetLen: number, hookTimeoutMs: number) => {
        let error: Error | undefined;
        while (activeScopes.length > targetLen) {
          const closing = activeScopes.pop()!;
          const customDefs = scopeCustomFixtures.get(closing.id);
          scopeCustomFixtures.delete(closing.id);
          for (const h of closing.afterAllHooks) {
            try {
              await runHook(h, 'afterAll', hookTimeoutMs, customDefs);
            } catch (cause) {
              if (!failedScopeErrors.has(closing.id)) {
                error ??= cause instanceof Error ? cause : new Error(String(cause));
                // Restart the outer scopes before the next test after a failed teardown.
                targetLen = 0;
              }
            }
          }
        }
        return error;
      };

      const sharedDepth = (next?: RegisteredTest) => {
        if (next && !workerFixtures.compatible(next)) return 0;
        let depth = 0;
        while (depth < activeScopes.length && next?.scopes[depth]?.id === activeScopes[depth].id) depth++;
        return depth;
      };

      // Serial groups whose test failed: the rest of the group is skipped, as in Playwright.
      const failedSerial = new Set<number>();
      const filePrevTestIdAttr = getTestIdAttribute();
      try {
        for (const [testIndex, t] of selected.entries()) {
          const useOpts: PlayRightUseOptions = {
            ...(config.use ?? {}),
            ...(job.projectUse ?? {}),
            ...t.useOptions,
            ...matrixUse,
          };
          if (serverOrigin && useOpts.baseURL) {
            useOpts.baseURL = resolveBaseURL(useOpts.baseURL, serverOrigin);
          }
          let engine: EngineName = 'chromium';
          let engineResolveErr: Error | null = null;
          try {
            engine = resolveEngine(job.engineOverride ?? job.matrixCell?.engine, useOpts);
          } catch (err) {
            engineResolveErr = err instanceof Error ? err : new Error(String(err));
          }
          const projectName = job.projectName ?? '';

          if (t.skip || t.scopes.some(scope => failedScopeErrors.has(scope.id)) || (t.serialScopeId !== undefined && failedSerial.has(t.serialScopeId))) {
            emitEvent({
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'skipped',
              durationMs: 0,
              telemetryEvents: [],
            });
            continue;
          }

          const baseTimeoutMs =
            t.timeoutMs ??
            job.timeoutMs ??
            job.projectTimeoutMs ??
            activeProjectCfg?.timeout ??
            config.timeout ??
            30_000;
          const testTimeoutMs = baseTimeoutMs * (t.slow ? 3 : 1);
          const maxAttempts =
            1 +
            (t.retries ??
              job.retries ??
              job.projectRetries ??
              activeProjectCfg?.retries ??
              config.retries ??
              0);
          // The coordinator killed the worker that was running this test (blocked event loop): go
          // on with the next attempt, or report the failure when no retry is left.
          const resumed = (job.resumeAttempts ?? []).find(
            (r) =>
              r.file === absFile &&
              r.line === t.line &&
              r.titlePath.length === t.titlePath.length &&
              r.titlePath.every((part, i) => part === t.titlePath[i])
          );
          if (resumed && resumed.attempt >= maxAttempts) {
            hadFailure = true;
            emitEvent({
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'failed',
              retry: resumed.attempt - 1,
              durationMs: resumed.durationMs,
              errorMessage: resumed.errorMessage,
              telemetryEvents: [],
            });
            if (t.serialScopeId !== undefined) failedSerial.add(t.serialScopeId);
            continue;
          }

          await closeScopesDownTo(sharedDepth(t), testTimeoutMs);
          hookUse = useOpts;
          const workerIndex = workerFixtures.forTest(t);
          if (workerInfo.workerIndex !== workerIndex) {
            workerInfo.workerIndex = workerIndex;
            emitEvent({ type: 'worker_index', index: workerIndex });
          }

          // No watchdog yet: it is armed by the `test_timeout` events of each hook and attempt, so
          // this group's beforeAll and the engine warm-up do not count against the test.
          emitEvent({
            type: 'test_begin',
            file: absFile,
            line: t.line,
            title: t.title,
            titlePath: t.titlePath,
            projectName,
            engine,
            timeoutMs: testTimeoutMs,
          });

          const enterScopes = async () => {
            for (let i = activeScopes.length; i < t.scopes.length; i++) {
              const entering = t.scopes[i];
              activeScopes.push(entering);
              scopeCustomFixtures.set(entering.id, t.customFixtures);
              for (const h of entering.beforeAllHooks) {
                try {
                  await runHook(h, 'beforeAll', testTimeoutMs, t.customFixtures);
                } catch (cause) {
                  const error = cause instanceof Error ? cause : new Error(String(cause));
                  if (hookRetry + 1 === maxAttempts) failedScopeErrors.set(entering.id, error);
                  return error;
                }
              }
            }
          };

          const selectedFixtures = selectFixtures(t);

          let finalEvent: TestResultEvent | null = null;

          for (let attempt = resumed?.attempt ?? 0; attempt < maxAttempts; attempt++) {
            hookRetry = attempt;
            const setupError = await enterScopes();
            if (setupError) {
              await closeScopesDownTo(0, testTimeoutMs);
              finalEvent = {
                type: 'test_result', file: absFile, line: t.line, title: t.title,
                titlePath: t.titlePath, projectName, engine, status: 'failed',
                retry: attempt, durationMs: 0, errorMessage: setupError.message, telemetryEvents: [],
              };
              continue;
            }
            // Strictly lazy engine warm-up: only warm when the test (or its fixtures/hooks)
            // actually requests `page`, `context`, or `browser`, and only after `beforeAll` passes.
            if (!engineResolveErr && (selectedFixtures.needsBrowserContext || selectedFixtures.needsBrowser)) {
              await ensureEngineWarmed(runtime, job.socketPath, engine, testTimeoutMs);
            }
            const started = Date.now();
            const slugParts = [path.basename(absFile, '.ts'), ...t.titlePath, projectName];
            if (job.projectIndex !== undefined && !projectConfig(job, config)?.name) {
              slugParts.push(`project-${job.projectIndex + 1}`);
            }
            if (attempt > 0) slugParts.push(`retry${attempt}`);
            // As in Playwright, each repetition has its own directory (the suffix is never cut).
            const repeatSuffix = job.repeatEachIndex ? `-repeat${job.repeatEachIndex}` : '';
            const outputDir = path.join(job.resultsDir, slugify(slugParts) + repeatSuffix);
            const projectCfg = activeProjectCfg;
            const snapshotPathTemplate =
              projectCfg?.snapshotPathTemplate ?? config.snapshotPathTemplate;
            const rawTestDir = projectCfg?.testDir ?? config.testDir;
            if (rawTestDir?.includes('\0')) {
              throw new Error('Invalid testDir: NUL byte is not allowed');
            }
            const resolvedTestDir = rawTestDir
              ? path.resolve(fileConfigDir, rawTestDir)
              : fileConfigDir;
            const rawSnapshotDir =
              projectCfg?.snapshotDir ?? config.snapshotDir ?? useOpts.snapshotDir;
            const resolvedSnapshotDir = rawSnapshotDir
              ? path.resolve(fileConfigDir, rawSnapshotDir)
              : resolvedTestDir;
            const rawRelFile = path.relative(resolvedTestDir, absFile).split(path.sep).join('/');
            const relSpecFile =
              rawRelFile && !rawRelFile.startsWith('..') && !path.isAbsolute(rawRelFile)
                ? rawRelFile
                : path.basename(absFile);
            const fullTitlePath = [relSpecFile, ...t.titlePath];
            const fileHash = createHash('sha1').update(relSpecFile).digest('hex').slice(0, 20);
            const testHash = createHash('sha1')
              .update(`${projectName}\0${fullTitlePath.join('\0')}`)
              .digest('hex')
              .slice(0, 20);
            const testId = `${fileHash}-${testHash}`;
            const testInfo: TestInfo = {
              testId,
              duration: 0,
              skip(condition = true, description) {
                if (!condition) return;
                testInfo.expectedStatus = 'skipped';
                testInfo.annotations.push({ type: 'skip', description });
                throw new Error(`__PR_SKIP__:${description ?? ''}`);
              },
              fail(condition = true, description) {
                if (!condition) return;
                (globalThis as Record<string, unknown>).__playrightActiveTestExpectedFail = {
                  reason: description ?? '',
                };
                testInfo.expectedStatus = 'failed';
                testInfo.annotations.push({ type: 'fail', description });
              },
              fixme(condition = true, description) {
                if (!condition) return;
                testInfo.expectedStatus = 'skipped';
                testInfo.annotations.push({ type: 'fixme', description });
                throw new Error(`__PR_SKIP__:${description ?? ''}`);
              },
              slow(condition = true, description) {
                if (!condition) return;
                const holder = testInfo as TestInfo & { __slowApplied?: boolean };
                if (!holder.__slowApplied) {
                  holder.__slowApplied = true;
                  testInfo.setTimeout(testInfo.timeout * 3);
                }
                testInfo.annotations.push({ type: 'slow', description });
              },
              setTimeout(ms: number) {
                testInfo.timeout = ms;
                const setter = (globalThis as Record<string, unknown>).__playrightSetActiveTestTimeout as
                  | ((v: number) => void)
                  | undefined;
                setter?.(ms);
              },
              title: t.title,
              titlePath: fullTitlePath,
              file: absFile,
              line: t.line,
              column: t.column ?? 1,
              fn: t.fn,
              retry: attempt,
              projectName,
              project: { name: projectName, use: { ...useOpts } },
              config,
              ...(job.matrixCell ? { matrixCell: { ...job.matrixCell } } : {}),
              workerIndex: workerInfo.workerIndex,
              parallelIndex: job.parallelIndex ?? 0,
              repeatEachIndex: job.repeatEachIndex ?? 0,
              outputDir,
              snapshotDir: resolvedSnapshotDir,
              snapshotSuffix: process.platform,
              snapshotPath: (...segments: string[]) => {
                if (snapshotPathTemplate) {
                  return expandSnapshotPathTemplate({
                    template: snapshotPathTemplate,
                    testDir: resolvedTestDir,
                    snapshotDir: resolvedSnapshotDir,
                    absFile,
                    projectName,
                    titlePath: t.titlePath,
                    segments,
                  });
                }
                if (job.matrixCell) {
                  return buildMatrixSnapshotPath({
                    absFile,
                    snapshotDir: useOpts.snapshotDir ?? '__screenshots__',
                    projectName,
                    segments,
                  });
                }
                const defaultPath = path.join(
                  path.dirname(absFile),
                  useOpts.snapshotDir ?? '__screenshots__',
                  path.basename(absFile),
                  ...segments
                );
                // Fallback to Playwright's standard `<spec>-snapshots/<name>-<project>-<platform><ext>`
                // directory when no explicit snapshotDir/template is set and the default path doesn't exist (#220).
                if (!rawSnapshotDir && !fsSync.existsSync(defaultPath)) {
                  const pwDir = `${absFile}-snapshots`;
                  if (fsSync.existsSync(pwDir)) {
                    const resolvedPwDir = path.resolve(pwDir);
                    const plat = process.platform;
                    const safeProject = sanitizeForFilePath(projectName);
                    const last = segments[segments.length - 1] ?? 'snapshot.png';
                    const ext = path.extname(last);
                    const stem = ext ? last.slice(0, -ext.length) : last;
                    const prefix = segments.slice(0, -1);
                    const candidates = [
                      path.join(pwDir, ...prefix, `${stem}-${safeProject}-${plat}${ext}`),
                      path.join(pwDir, ...prefix, `${stem}-${plat}${ext}`),
                      path.join(pwDir, ...segments),
                    ];
                    for (const cand of candidates) {
                      const resolvedCand = path.resolve(cand);
                      if (
                        resolvedCand.startsWith(resolvedPwDir + path.sep) &&
                        fsSync.existsSync(resolvedCand)
                      ) {
                        return cand;
                      }
                    }
                  }
                }
                return defaultPath;
              },
              timeout: baseTimeoutMs,
              status: 'passed',
              expectedStatus: 'passed',
              get error() {
                return testInfo.errors[0];
              },
              errors: [],
              annotations: [...t.annotations],
              tags: [...t.tags],
              attachments: [],
              outputPath: (...segments: string[]) => {
                const target = path.join(outputDir, ...segments);
                fsSync.mkdirSync(path.dirname(target), { recursive: true });
                return target;
              },
              attach: async (name, options) => {
                const contentType =
                  options.contentType ?? (options.path ? 'application/octet-stream' : 'text/plain');
                if (options.path) {
                  testInfo.attachments.push({ name, contentType, path: path.resolve(options.path) });
                  return;
                }
                const body = Buffer.isBuffer(options.body)
                  ? options.body
                  : Buffer.from(String(options.body ?? ''), 'utf8');
                await fs.mkdir(outputDir, { recursive: true });
                const target = path.join(outputDir, `attachment-${testInfo.attachments.length + 1}-${slugify([name])}`);
                const file = await writeAttachment(job, target, body);
                testInfo.attachments.push({ name, contentType, path: file, body });
              },
            };
            beginTestAbortScope();
            const prevTestIdAttr = getTestIdAttribute();
            if (useOpts.testIdAttribute) {
              selectors.setTestIdAttribute(useOpts.testIdAttribute);
            }
            if ((engine === 'webkit' || engine === 'ios-safari') && useOpts.locale && !runtime.warnedWebkitLocale) {
              runtime.warnedWebkitLocale = true;
              console.error(
                '[playright] note: on WebKit, `locale` is emulated for page JavaScript (navigator.language, ' +
                  'Intl, Date); the Accept-Language request header keeps the system value.'
              );
            }

            let cleanupExtras: (() => Promise<void>) | null = null;

            const expectCtx = {
              testInfo,
              engine,
              updateSnapshots: job.updateSnapshots,
              defaultExpectTimeout: config.expect?.timeout ?? 5000,
              snapshotDir: useOpts.snapshotDir ?? '__screenshots__',
              hasSnapshotPathTemplate: Boolean(snapshotPathTemplate || job.matrixCell),
              defaultVisualOpts: config.expect?.toMatchScreenshot,
              defaultToPass: config.expect?.toPass,
              lastFailedLocator: undefined as string | undefined,
              lastExpected: undefined as string | undefined,
              lastActual: undefined as string | undefined,
              lastDiffPaths: undefined as { expected: string; actual: string; diff?: string } | undefined,
              lastNearMatches: undefined as
                | Array<{
                    ref_id: number;
                    role: string;
                    name: string;
                    test_id?: string;
                    placeholder?: string;
                  }>
                | undefined,
              softErrors: [] as Error[],
              screenshotSeq: 0,
            };
            setActiveExpectContext(expectCtx);

            let sessionId: string | null = null;
            let context: BrowserContextImpl | null = null;
            let page: PageImpl | null = null;
            let effectiveUse: PlayRightUseOptions = { ...useOpts };
            let effectiveVideoCfg = resolveVideoConfig(useOpts.video);
            let effectiveTraceCfg = resolveTraceConfig(useOpts.trace);
            let autoTracingStarted = false;
            let mockVaultSession: MockVaultSession | null = null;
            const visitedRoutes = new Set<string>();
            const recordVisitedRoute = (rawUrlOrPath: string, priority = false) => {
              if (!rawUrlOrPath) return;
              if (!priority && visitedRoutes.size >= 64) return;
              if (priority && visitedRoutes.size >= 128) return;
              if (rawUrlOrPath.startsWith('/')) {
                const p = rawUrlOrPath.length > 1 ? rawUrlOrPath.replace(/\/+$/, '') : rawUrlOrPath;
                if (p) visitedRoutes.add(p.toLowerCase());
                return;
              }
              if (
                rawUrlOrPath.startsWith('about:') ||
                rawUrlOrPath.startsWith('data:') ||
                rawUrlOrPath.startsWith('blob:')
              ) {
                return;
              }
              try {
                const u = new URL(rawUrlOrPath);
                const p = u.pathname.length > 1 ? u.pathname.replace(/\/+$/, '') : u.pathname;
                if (p) visitedRoutes.add(p.toLowerCase());
              } catch {
                // Ignore non-URL strings
              }
            };
            let failedErr: unknown = null;
            let skippedDynamic = false;
            let failureSomPath: string | undefined;
            let telemetryEvents: Array<Record<string, unknown>> = [];

            try {
              const configDir = job.configPath ? path.dirname(job.configPath) : process.cwd();
              // The options the context was made with (after option fixtures resolved): later
              // contexts and request contexts inherit them, as in Playwright.
              effectiveUse = { ...useOpts };
              let mainContext: BrowserContextImpl | null = null;
              const extraContexts: BrowserContextImpl[] = [];
              const requestContexts: APIRequestContextImpl[] = [];
              const newRequestContext = async (o: APIRequestNewContextOptions = {}) => {
                const merged = {
                  baseURL: 'baseURL' in o ? o.baseURL : effectiveUse.baseURL,
                  extraHTTPHeaders: 'extraHTTPHeaders' in o ? o.extraHTTPHeaders : effectiveUse.extraHTTPHeaders,
                  ignoreHTTPSErrors: 'ignoreHTTPSErrors' in o ? o.ignoreHTTPSErrors : effectiveUse.ignoreHTTPSErrors,
                  storageState: 'storageState' in o ? o.storageState : effectiveUse.storageState,
                };
                const jar = new CookieJar();
                const state = await loadStorageState(merged.storageState, configDir);
                jar.add(state?.cookies);
                const rc = new APIRequestContextImpl({
                  baseURL: merged.baseURL,
                  extraHTTPHeaders: merged.extraHTTPHeaders,
                  ignoreHTTPSErrors: merged.ignoreHTTPSErrors,
                  cookies: jarCookieStore(jar),
                  timeout: o.timeout,
                });
                requestContexts.push(rc);
                return rc;
              };
              const extraTracedContexts: BrowserContextImpl[] = [];
              const browserCdpSessions: BrowserCDPSessionImpl[] = [];
              const browserTracingState = { active: false };
              const browser = makeBrowser({
                client,
                socketPath: job.socketPath,
                engine,
                configDir,
                baseUse: () => effectiveUse,
                mainContext: () => mainContext,
                extraContexts,
                extraTracedContexts,
                autoTrace: () => ({
                  enabled: shouldRecordTrace(effectiveTraceCfg.mode, attempt),
                  screenshots: effectiveTraceCfg.screenshots,
                  snapshots: effectiveTraceCfg.snapshots,
                  sources: effectiveTraceCfg.sources,
                  title: t.titlePath.join(' › '),
                }),
                browserCdpSessions,
                browserTracingState,
                ensureWarmed: (targetEngine = engine) =>
                  ensureEngineWarmed(runtime, job.socketPath, targetEngine, testTimeoutMs),
                onVisitedRoutes: (routes) => {
                  for (const r of routes) recordVisitedRoute(r, true);
                },
              });
              cleanupExtras = async () => {
                const attemptFailedForExtra =
                  !skippedDynamic && (!!failedErr || expectCtx.softErrors.length > 0);
                const retainExtra =
                  !skippedDynamic &&
                  shouldRetainTrace(effectiveTraceCfg.mode, attempt, attemptFailedForExtra);
                for (let i = 0; i < extraTracedContexts.length; i++) {
                  const ctx = extraTracedContexts[i];
                  if (!ctx.isTracingActive()) continue;
                  try {
                    if (retainExtra) {
                      const extraTracePath = testInfo.outputPath(`trace-context-${i + 1}.zip`);
                      await ctx.tracing.stop({ path: extraTracePath });
                      if (fsSync.existsSync(extraTracePath)) {
                        testInfo.attachments.push({
                          name: `trace-context-${i + 1}`,
                          contentType: 'application/zip',
                          path: extraTracePath,
                        });
                      }
                    } else {
                      await ctx.tracing.stop();
                    }
                  } catch {
                    // Best-effort extra context trace finalization
                  }
                }
                if (browserTracingState.active) {
                  browserTracingState.active = false;
                  await client
                    .send('default', 'browser_stop_tracing', { engine }, { privileged: true })
                    .catch(() => undefined);
                }
                for (const cdp of browserCdpSessions) {
                  await cdp.detach().catch(() => undefined);
                }
                await closeContexts(extraContexts);
                for (const rc of requestContexts) await rc.dispose();
              };

              const effectiveTimeout = testTimeoutMs;
              // A `test.slow()` inside the body must not triple it a second time.
              if (t.slow) (testInfo as TestInfo & { __slowApplied?: boolean }).__slowApplied = true;
              if (engineResolveErr) {
                throw engineResolveErr;
              }
              const createBrowserFixtures = async (resolvedOpts: Record<string, unknown>) => {
                const ctxUse: PlayRightUseOptions = { ...useOpts };
                for (const k of CONTEXT_OPTION_KEYS) {
                  if (k in resolvedOpts) (ctxUse as Record<string, unknown>)[k] = resolvedOpts[k];
                }
                effectiveUse = ctxUse;
                effectiveVideoCfg = resolveVideoConfig(ctxUse.video);
                effectiveTraceCfg = resolveTraceConfig(ctxUse.trace);
                const made: Record<string, unknown> = {};
                if (selectedFixtures.needsBrowserContext) {
                  const recordMainVideo = shouldRecordVideo(effectiveVideoCfg.mode, attempt);
                  const mainRecordVideo: RecordVideoOptions | undefined = recordMainVideo
                    ? {
                        dir: outputDir,
                        ...(effectiveVideoCfg.size ? { size: effectiveVideoCfg.size } : {}),
                      }
                    : undefined;
                  const leased = await leaseBrowserContext(
                    client,
                    job.socketPath,
                    engine,
                    ctxUse,
                    configDir,
                    mainRecordVideo
                  );
                  sessionId = leased.sessionId;
                  context = leased.context;
                  page = leased.page;
                  mainContext = leased.context;
                  if (
                    ctxUse.mock !== undefined ||
                    (process.env.PLAYRIGHT_MOCK && process.env.PLAYRIGHT_MOCK.trim())
                  ) {
                    const { MockVaultSession, resolveMockConfig } = await import('./mock-vault.ts');
                    const mockCfg = resolveMockConfig(
                      ctxUse.mock,
                      process.env.PLAYRIGHT_MOCK,
                      process.env.PLAYRIGHT_MOCK_DIR
                    );
                    if (mockCfg) {
                      const relSpec = path.relative(process.cwd(), absFile).replace(/\\/g, '/');
                      const vaultTestId = `${relSpec}::${t.titlePath.join(' › ')}`;
                      mockVaultSession = await MockVaultSession.attach(
                        leased.context,
                        vaultTestId,
                        process.cwd(),
                        mockCfg
                      );
                    }
                  }
                  if (shouldRecordTrace(effectiveTraceCfg.mode, attempt)) {
                    await leased.context.tracing.start({
                      title: t.titlePath.join(' › '),
                      screenshots: effectiveTraceCfg.screenshots,
                      snapshots: effectiveTraceCfg.snapshots,
                      sources: effectiveTraceCfg.sources,
                    });
                    autoTracingStarted = true;
                  }
                  leased.context.setBrowser(browser);
                  made.page = leased.page;
                  made.context = leased.context;
                }
                if (selectedFixtures.needsRequest) {
                  // The `request` fixture: its own cookie jar, seeded from `storageState`.
                  made.request = await newRequestContext();
                }
                return made;
              };
              await runWithFixtures(
                t,
                selectedFixtures,
                {
                  ...useOpts,
                  __createBrowserFixtures: createBrowserFixtures,
                  baseURL: useOpts.baseURL,
                  browserName: engine,
                  browser,
                  playwright: { request: { newContext: newRequestContext }, selectors },
                  storageState: useOpts.storageState,
                  extraHTTPHeaders: useOpts.extraHTTPHeaders,
                  ignoreHTTPSErrors: useOpts.ignoreHTTPSErrors,
                  viewport: useOpts.viewport,
                  deviceScaleFactor: useOpts.deviceScaleFactor,
                  locale: useOpts.locale,
                  timezoneId: useOpts.timezoneId,
                  colorScheme: useOpts.colorScheme,
                  reducedMotion: useOpts.reducedMotion,
                  forcedColors: useOpts.forcedColors,
                  contrast: useOpts.contrast,
                  offline: useOpts.offline,
                  geolocation: useOpts.geolocation,
                  userAgent: useOpts.userAgent,
                  isMobile: useOpts.isMobile,
                  hasTouch: useOpts.hasTouch,
                  httpCredentials: useOpts.httpCredentials,
                  javaScriptEnabled: useOpts.javaScriptEnabled,
                  permissions: useOpts.permissions,
                  acceptDownloads: useOpts.acceptDownloads,
                  proxy: useOpts.proxy,
                  recordHar: useOpts.recordHar,
                  trace: useOpts.trace,
                  video: useOpts.video,
                  mock: useOpts.mock,
                },
                testInfo,
                effectiveTimeout,
                (err) => {
                  const ids = new Set<string>();
                  if (sessionId) ids.add(sessionId);
                  for (const c of [...(mainContext ? [mainContext] : []), ...extraContexts]) {
                    for (const p of c.pages()) ids.add((p as PageImpl).sessionId);
                  }
                  abortRunningTest(err, [...ids]);
                },
                useOpts as Record<string, unknown>,
                workerFixtures,
                workerInfo
              );
            } catch (err) {
              if (err instanceof Error && err.message.startsWith('__PR_SKIP__:')) {
                skippedDynamic = true;
              } else {
                failedErr = err;
              }
            } finally {
              // Run automatic quality gates (`use.audit` or `--audit`) on passing tests while page is still open.
              if (
                !skippedDynamic &&
                failedErr === null &&
                expectCtx.softErrors.length === 0 &&
                (effectiveUse.audit !== undefined ||
                  Boolean(process.env.PLAYRIGHT_AUDIT && process.env.PLAYRIGHT_AUDIT.trim()))
              ) {
                const { resolveAuditConfig, runConfiguredAudits } = await import('./audits/index.ts');
                let auditCfg: ReturnType<typeof resolveAuditConfig>;
                try {
                  auditCfg = resolveAuditConfig(
                    effectiveUse.audit,
                    process.env.PLAYRIGHT_AUDIT
                  );
                } catch (cfgErr) {
                  failedErr = cfgErr;
                  auditCfg = undefined;
                }
                if (auditCfg) {
                  const candidatePage =
                    page && !page.isClosed()
                      ? page
                      : context
                        ? ((context.pages().find((p) => !p.isClosed()) as PageImpl | undefined) ?? null)
                        : null;
                  const pageUrl = candidatePage ? candidatePage.url() : '';
                  const isBlankPage = !pageUrl || pageUrl === 'about:blank';
                  if (candidatePage && !isBlankPage) {
                    const AUDIT_TIMEOUT_MS = 15_000;
                    let auditTimer: ReturnType<typeof setTimeout> | undefined;
                    try {
                      const auditReport = await Promise.race([
                        runConfiguredAudits(candidatePage, auditCfg),
                        new Promise<never>((_, reject) => {
                          auditTimer = setTimeout(
                            () => reject(new Error(`Quality gate audit timed out after ${AUDIT_TIMEOUT_MS}ms`)),
                            AUDIT_TIMEOUT_MS
                          );
                        }),
                      ]);
                      await fs.mkdir(outputDir, { recursive: true });
                      const auditBody = Buffer.from(JSON.stringify(auditReport, null, 2), 'utf8');
                      const auditPath = await writeAttachment(
                        job,
                        path.join(outputDir, 'playright-audit.json'),
                        auditBody
                      );
                      testInfo.attachments.push({
                        name: 'playright-audit',
                        contentType: 'application/json',
                        path: auditPath,
                      });
                      if (!auditReport.passed) {
                        if (auditReport.mode === 'warn') {
                          const warningText = auditReport.failures.join('\n\n');
                          testInfo.annotations.push({
                            type: 'audit-warning',
                            description: warningText,
                          });
                          process.stderr.write(
                            `[playright audit warning] ${t.titlePath.join(' › ')}:\n${warningText}\n`
                          );
                        } else {
                          failedErr = new Error(auditReport.failures.join('\n\n'));
                        }
                      }
                    } catch (auditErr) {
                      failedErr = auditErr;
                    } finally {
                      if (auditTimer !== undefined) clearTimeout(auditTimer);
                    }
                  }
                }
              }
              if (page && !page.isClosed()) {
                recordVisitedRoute(page.url(), true);
              }
              if (
                mockVaultSession &&
                !skippedDynamic &&
                failedErr === null &&
                expectCtx.softErrors.length === 0
              ) {
                try {
                  await mockVaultSession.flush();
                } catch (mockErr) {
                  failedErr = mockErr;
                }
              }
              selectors.setTestIdAttribute(prevTestIdAttr);
              setActiveExpectContext(null);
              if (cleanupExtras) await cleanupExtras();
              // Set from the fixture step (a closure), which narrowing cannot see.
              const madeContext = context as BrowserContextImpl | null;
              if (madeContext && autoTracingStarted && madeContext.isTracingActive()) {
                const attemptFailedForTrace =
                  !skippedDynamic && (!!failedErr || expectCtx.softErrors.length > 0);
                try {
                  if (
                    !skippedDynamic &&
                    shouldRetainTrace(effectiveTraceCfg.mode, attempt, attemptFailedForTrace)
                  ) {
                    const tracePath = testInfo.outputPath('trace.zip');
                    await madeContext.tracing.stop({ path: tracePath });
                    if (fsSync.existsSync(tracePath)) {
                      testInfo.attachments.push({
                        name: 'trace',
                        contentType: 'application/zip',
                        path: tracePath,
                      });
                    }
                  } else {
                    await madeContext.tracing.stop();
                  }
                } catch {
                  // Best-effort trace finalization
                }
              }
              if (madeContext) {
                try {
                  await madeContext.close();
                } catch {
                  // Best-effort cleanup
                }
              }
            }

            if (!skippedDynamic && expectCtx.softErrors.length > 0) {
              const softSummary = expectCtx.softErrors
                .map((e, i) => `Soft assertion ${i + 1}: ${e.message}`)
                .join('\n');
              if (failedErr === null) {
                failedErr =
                  expectCtx.softErrors.length === 1
                    ? expectCtx.softErrors[0]
                    : new Error(softSummary);
              } else {
                const primaryMsg =
                  failedErr instanceof Error ? failedErr.message : String(failedErr);
                failedErr = new Error(`${primaryMsg}\n${softSummary}`);
              }
            }

            if (sessionId) {
              try {
                if (failedErr && useOpts.screenshot !== 'off') {
                  await fs.mkdir(outputDir, { recursive: true });
                  failureSomPath = path.join(outputDir, 'failure-som.webp');
                  const occupied = (p: string): boolean => {
                    try {
                      fsSync.lstatSync(p);
                      return true;
                    } catch {
                      return false;
                    }
                  };
                  if (job.retentionDir && occupied(failureSomPath)) {
                    let candidate = path.join(outputDir, `${Date.now()}-failure-som.webp`);
                    let seq = 1;
                    while (occupied(candidate)) {
                      candidate = path.join(outputDir, `${Date.now()}${seq++}-failure-som.webp`);
                    }
                    failureSomPath = candidate;
                  }
                }
                const failMsgForRelease =
                  !skippedDynamic && failedErr
                    ? failedErr instanceof Error
                      ? failedErr.message
                      : String(failedErr)
                    : undefined;
                const failStackForRelease =
                  !skippedDynamic && failedErr instanceof Error ? failedErr.stack : undefined;
                const relResp = await client.send(
                  sessionId,
                  'release_test_context',
                  {
                    capture_failure_snap: failureSomPath,
                    failed: !skippedDynamic && !!failedErr,
                    ...(!skippedDynamic && !!failedErr ? { flight_output_dir: outputDir } : {}),
                    attempt,
                    title: t.titlePath.join(' › '),
                    ...(failMsgForRelease ? { failure_message: failMsgForRelease } : {}),
                    ...(failStackForRelease ? { failure_stack: failStackForRelease } : {}),
                  },
                  { privileged: true }
                );
                telemetryEvents =
                  ((relResp.data?.payload as Array<Record<string, unknown>>) ?? []);
                if (Array.isArray(relResp.visited_routes)) {
                  for (const route of relResp.visited_routes) {
                    if (typeof route === 'string' && route) {
                      recordVisitedRoute(route, true);
                    }
                  }
                }
              } catch {
                // Best-effort release if daemon closed session
              }
            }

            if (failureSomPath && !fsSync.existsSync(failureSomPath)) failureSomPath = undefined;
            // Keep shared scopes open across successful tests. A retry starts
            // with fresh beforeAll hooks, and a failure must finish afterAll
            // before the coordinator can stop us at the failure limit.
            let nextIndex = testIndex + 1;
            while (selected[nextIndex]?.skip) nextIndex++;
            const depth = failedErr ? 0 : sharedDepth(selected[nextIndex]);
            const teardownError = await closeScopesDownTo(depth, testTimeoutMs);
            if (teardownError && !failedErr) {
              failedErr = teardownError;
              skippedDynamic = false;
            }
            const preserveOutput = config.preserveOutput ?? 'always';
            const attemptFailed = !skippedDynamic && !!failedErr;
            const madeCtxForVideo = context as BrowserContextImpl | null;
            if (madeCtxForVideo && shouldRecordVideo(effectiveVideoCfg.mode, attempt)) {
              for (const video of madeCtxForVideo.videos()) {
                if (effectiveVideoCfg.mode === 'retain-on-failure' && !attemptFailed) {
                  await video.delete().catch(() => {});
                } else if (!skippedDynamic) {
                  try {
                    const vp = await video.path();
                    if (vp && fsSync.existsSync(vp)) {
                      testInfo.attachments.push({
                        name: 'video',
                        contentType: 'video/webm',
                        path: vp,
                      });
                    }
                  } catch {
                    // Best-effort video attachment
                  }
                }
              }
            }
            const hasAuditWarning = testInfo.annotations.some((a) => a.type === 'audit-warning');
            if (
              preserveOutput === 'never' ||
              (preserveOutput === 'failures-only' && !attemptFailed && !hasAuditWarning)
            ) {
              await fs.rm(outputDir, { recursive: true, force: true }).catch(() => {});
              if (preserveOutput === 'never') {
                failureSomPath = undefined;
              }
            }
            const reportedAttachments = testInfo.attachments
              .filter((a) => typeof a.path === 'string' && fsSync.existsSync(a.path))
              .map((a) => ({ name: a.name, contentType: a.contentType, path: a.path }));
            const durationMs = Date.now() - started;

            if (skippedDynamic) {
              finalEvent = {
                type: 'test_result',
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: 'skipped',
                durationMs,
                telemetryEvents: [],
                ...(reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}),
              };
              break;
            }

            if (!failedErr) {
              finalEvent = {
                type: 'test_result',
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: 'passed',
                retry: attempt,
                durationMs,
                telemetryEvents: [],
                ...(visitedRoutes.size > 0 ? { visitedRoutes: [...visitedRoutes] } : {}),
                ...(reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}),
              };
              break;
            }

            const errMsg =
              failedErr instanceof Error ? failedErr.message : String(failedErr);
            const rpcErr = isPlayRightRpcError(failedErr) ? failedErr : null;

            finalEvent = {
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'failed',
              retry: attempt,
              durationMs,
              errorMessage: errMsg,
              errorLocation: errorLocationInSpec(failedErr, absFile),
              locator: expectCtx.lastFailedLocator,
              expected: expectCtx.lastExpected ?? rpcErr?.expected,
              actual: expectCtx.lastActual ?? rpcErr?.actual,
              nearMatches: expectCtx.lastNearMatches ?? rpcErr?.nearMatches,
              failureSomPath,
              diffPaths: expectCtx.lastDiffPaths,
              telemetryEvents,
              ...(visitedRoutes.size > 0 ? { visitedRoutes: [...visitedRoutes] } : {}),
              ...(reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}),
            };
            // A baseline written by this attempt would make the retry compare the page with
            // itself and report a pass: the first run must stay failed.
            if (/A snapshot doesn't exist at /.test(errMsg)) break;
          }

          if (finalEvent) {
            if (finalEvent.status === 'failed') {
              hadFailure = true;
              if (t.serialScopeId !== undefined) failedSerial.add(t.serialScopeId);
              // Only the coordinator knows the aggregate count across slots
              // and whether this result is quarantined.
              if (job.maxFailures) {
                emitEvent({ ...finalEvent, awaitFailureDecision: true });
                const shouldStop = await waitForFailureDecision(readFailureDecision);
                if (shouldStop) {
                  let count = selected.length - testIndex - 1;
                  for (const other of loadedSuites.slice(suiteIndex + 1)) {
                    count += selectTests(job, config, other.reg, other.absFile, other.rawFile).length;
                  }
                  if (count > 0) emitEvent({ type: 'tests_not_run', count });
                  return { hadFailure };
                }
                continue;
              }
            }
            emitEvent(finalEvent);
          }
        }
      } finally {
        await closeScopesDownTo(
          0,
          job.timeoutMs ?? job.projectTimeoutMs ?? activeProjectCfg?.timeout ?? config.timeout ?? 30_000
        );
        selectors.setTestIdAttribute(filePrevTestIdAttr);
        await hookResources.dispose();
      }
      emitEvent({ type: 'file_done', file });
    }
    if (scopeTeardownError) {
      throw scopeTeardownError;
    }
    return { hadFailure };
}

async function runPersistentLoop(runtime: WorkerRuntime): Promise<void> {
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const iter = rl[Symbol.asyncIterator]();
  const readFailureDecision = async (): Promise<boolean> => {
    while (true) {
      const next = await iter.next();
      if (next.done) return true;
      const line = next.value.trim();
      if (!line) continue;
      try {
        const msg = JSON.parse(line) as { type?: string; stop?: boolean };
        if (msg.type === 'failure_decision') return Boolean(msg.stop);
        if (msg.type === 'shutdown') return true;
      } catch {
        if (line === '1' || line === '\x01') return true;
      }
      return false;
    }
  };
  try {
    while (true) {
      const next = await iter.next();
      if (next.done) break;
      const line = next.value.trim();
      if (!line) continue;
      let msg: { type?: string; job?: WorkerJob };
      try {
        msg = JSON.parse(line) as { type?: string; job?: WorkerJob };
      } catch (parseErr) {
        emitEvent({
          type: 'job_done',
          ok: false,
          had_failure: true,
          error: `Invalid persistent worker command: ${parseErr instanceof Error ? parseErr.message : String(parseErr)}`,
        });
        continue;
      }
      if (msg.type === 'shutdown') {
        break;
      }
      if (msg.type === 'run' && msg.job) {
        try {
          const { hadFailure } = await executeJob(msg.job, runtime, readFailureDecision);
          emitEvent({ type: 'job_done', ok: true, had_failure: hadFailure });
        } catch (err) {
          emitEvent({
            type: 'job_done',
            ok: false,
            had_failure: true,
            error: err instanceof Error ? (err.stack ?? err.message) : String(err),
          });
        }
      }
    }
  } finally {
    rl.close();
  }
}

async function main(): Promise<void> {
  const rawJob = process.env.PLAYRIGHT_WORKER_JOB;
  const persistent = process.env.PLAYRIGHT_WORKER_PERSISTENT === '1' && !rawJob;
  const runtime = createWorkerRuntime(persistent);

  // A timed-out test body cannot be cancelled; whatever it throws later must not take the
  // rest of the file down with it.
  process.on('unhandledRejection', (reason) => {
    // A timed-out body that was not awaiting its calls: expected, and already reported.
    if (isTestAbortedError(reason)) return;
    if (runtime.rejectHook) return runtime.rejectHook(reason);
    console.error(reason);
    process.exit(1);
  });

  try {
    if (persistent) {
      await runPersistentLoop(runtime);
      const teardownErr = await teardownWorkerScope(runtime);
      if (teardownErr) {
        const msg = teardownErr.stack ?? teardownErr.message;
        emitEvent({ type: 'worker_teardown_error', error: msg });
        console.error(msg);
        process.exitCode = 1;
      }
      return;
    }

    if (!rawJob) {
      throw new Error('PLAYRIGHT_WORKER_JOB not set');
    }
    const job = JSON.parse(rawJob) as WorkerJob;
    let jobErr: unknown = null;
    let hasJobErr = false;
    try {
      await executeJob(job, runtime);
    } catch (err) {
      jobErr = err;
      hasJobErr = true;
    }
    const teardownErr = await teardownWorkerScope(runtime);
    if (hasJobErr) throw jobErr;
    if (teardownErr) throw teardownErr;
  } finally {
    runtime.client?.close();
    runtime.client = null;
  }
}

// Exit explicitly once the results are flushed: a timed-out test may have left timers or
// sockets behind, and they must not keep the worker (and the whole run) alive.
const exitWhenFlushed = (code: number) => {
  process.exitCode = code;
  let exited = false;
  const done = () => {
    if (exited) return;
    exited = true;
    process.exit(code);
  };
  const flushStdout = () => {
    if (!process.stdout.isTTY) {
      process.stdout.end(done);
    } else {
      process.stdout.write('', done);
    }
  };
  if (code !== 0 && !process.stderr.isTTY) {
    process.stderr.write('', flushStdout);
  } else {
    flushStdout();
  }
  // Should the runtime never call back, exit anyway.
  const fallback = setTimeout(done, 2000);
  (fallback as { unref?: () => void }).unref?.();
};

main().then(
  () => exitWhenFlushed(typeof process.exitCode === 'number' ? process.exitCode : 0),
  (err) => {
    console.error(err);
    exitWhenFlushed(1);
  }
);
