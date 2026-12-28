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
  liftTestAbort,
  PlayRightRpcError,
  raceTestAbort,
  setTestDeadline,
  TestAbortedError,
  isTestAbortedError,
} from './ipc.ts';
import { CookieJar, type StorageStateLike } from './cookieJar.ts';
import { BrowserCDPSessionImpl } from './cdpSession.ts';
import { warmEngine } from './warmup.ts';
import { BrowserContextImpl } from './browserContext.ts';
import { PageImpl, viewportOf } from './page.ts';
import {
  fixtureParamNames,
  resetRegistry,
  type RegisteredTest,
  type SuiteRegistry,
  type TestScopeHooks,
  type RegisteredFixture,
} from './runner.ts';
import { getTestIdAttribute, selectors } from './selectors.ts';
import { sanitizeForFilePath } from './utils.ts';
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
  lineFilters?: Record<string, number> | null;
  projectName?: string | null;
  projectUse?: PlayRightUseOptions | null;
  engineOverride?: EngineName | null;
  /** Active `--matrix` cell metadata propagated from the Rust test runner. */
  matrixCell?: MatrixCellInfo | null;
  updateSnapshots: boolean;
  retries: number;
  forbidOnly?: boolean;
  resultsDir: string;
  retentionDir?: string;
  /** When set, this process only runs the config's global setup / teardown modules. */
  globalHooks?: { setup?: string | null; teardown?: string | null } | null;
  workerIndex?: number;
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
  /** CLI `--timeout` override (ms), superseding `config.timeout`. */
  timeoutMs?: number | null;
  /** Resolved config metadata (user `config.metadata` merged with `captureGitInfo`). */
  metadata?: Record<string, unknown> | null;
}

interface TestResultEvent {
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
  };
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
  ensureWarmed?: () => Promise<void>;
  onVisitedRoutes?: (routes: string[]) => void;
}): Browser {
  let tracingPath: string | null = null;
  const browser: Browser = {
    newContext: async (o: NewContextOptions = {}) => {
      if (args.ensureWarmed) await args.ensureWarmed();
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
        args.engine,
        ctxOpts,
        args.configDir,
        o.recordVideo
      );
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
    version: () => '',
    isConnected: () => true,
    newBrowserCDPSession: async (): Promise<CDPSession> => {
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
  'offline',
  'geolocation',
  'userAgent',
  'isMobile',
  'hasTouch',
  'httpCredentials',
  'javaScriptEnabled',
  'recordHar',
  'trace',
  'video',
  'mock',
] as const;

interface CachedWorkerFixture {
  key: string;
  optionSig: string;
  name: string;
  value: unknown;
  teardown: () => Promise<void>;
}

const canonicalObjectIds = new WeakMap<object, number>();
let nextCanonicalObjectId = 1;

function canonicalValue(val: unknown, seen = new Set<unknown>()): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === 'string' || typeof val === 'boolean') return val;
  if (typeof val === 'number') {
    if (Number.isNaN(val)) return '__pr_NaN__';
    if (!Number.isFinite(val)) return val > 0 ? '__pr_Inf__' : '__pr_-Inf__';
    return Object.is(val, -0) ? '__pr_-0__' : val;
  }
  if (typeof val === 'bigint') return `__pr_bigint__:${val.toString()}`;
  if (typeof val === 'symbol') return `__pr_symbol__:${String(val)}`;
  if (typeof val === 'function') {
    let id = canonicalObjectIds.get(val);
    if (!id) {
      id = nextCanonicalObjectId++;
      canonicalObjectIds.set(val, id);
    }
    return `__pr_fn__:${id}`;
  }
  if (val instanceof RegExp) return `__pr_re__:${val.source}/${val.flags}`;
  if (val instanceof Date) return `__pr_date__:${val.getTime()}`;
  if (val instanceof URL) return `__pr_url__:${val.href}`;
  if (typeof val === 'object') {
    if (seen.has(val)) return '__pr_cycle__';
    seen.add(val);
    try {
      if (Array.isArray(val)) {
        return val.map((item) => canonicalValue(item, seen));
      }
      const proto = Object.getPrototypeOf(val);
      if (proto === Object.prototype || proto === null) {
        const out: Record<string, unknown> = {};
        for (const k of Object.keys(val as Record<string, unknown>).sort()) {
          out[k] = canonicalValue((val as Record<string, unknown>)[k], seen);
        }
        return out;
      }
      let id = canonicalObjectIds.get(val);
      if (!id) {
        id = nextCanonicalObjectId++;
        canonicalObjectIds.set(val, id);
      }
      return `__pr_obj__:${id}`;
    } finally {
      seen.delete(val);
    }
  }
  return String(val);
}

/**
 * Computes a deterministic option signature for a worker-scoped fixture from all
 * transitive option/use dependencies active in `resolved`.
 */
function workerFixtureOptionSignature(
  name: string,
  defs: Record<string, RegisteredFixture>,
  resolved: Record<string, unknown>
): string {
  const optionKeys = new Set<string>();
  const visited = new Set<string>();
  const walk = (cur: string) => {
    if (visited.has(cur)) return;
    visited.add(cur);
    const def = defs[cur];
    if (!def) {
      if (cur !== 'browser' && cur !== 'playwright') {
        optionKeys.add(cur);
      }
      return;
    }
    if (def.isOption) {
      optionKeys.add(cur);
      return;
    }
    for (let layer: RegisteredFixture | undefined = def; layer; layer = layer.parent) {
      if (layer.isOption) {
        optionKeys.add(cur);
        break;
      }
      for (const dep of layer.deps ?? []) {
        if (dep !== cur) walk(dep);
      }
    }
  };
  walk(name);
  // Also include every active worker-scoped option fixture so `test.use(...)` overrides
  // across `describe` blocks consistently partition worker fixture state.
  for (const [k, def] of Object.entries(defs)) {
    if (def.isOption && def.scope === 'worker') {
      optionKeys.add(k);
    }
  }
  if (optionKeys.size === 0) return '';
  const sigObj: Record<string, unknown> = {};
  for (const k of [...optionKeys].sort()) {
    sigObj[k] = canonicalValue(resolved[k]);
  }
  return JSON.stringify(sigObj);
}

/**
 * Caches `scope: 'worker'` fixtures across tests (and across jobs in a persistent worker
 * while config/project/engine and option values match) and tears them down in reverse setup (LIFO) order.
 */
class WorkerFixtureStore {
  private scopeKey = '';
  private entries = new Map<string, CachedWorkerFixture>();
  private order: CachedWorkerFixture[] = [];

  async ensureScope(nextScopeKey: string, onScopeReset?: () => Promise<void>): Promise<unknown[]> {
    if (this.scopeKey === nextScopeKey) return [];
    const errors = await this.teardownAll();
    if (onScopeReset) await onScopeReset();
    this.scopeKey = nextScopeKey;
    return errors;
  }

  async resolveLayer(
    key: string,
    optionSig: string,
    name: string,
    fn: NonNullable<RegisteredFixture['fn']>,
    deps: Record<string, unknown>,
    workerInfo: WorkerInfo
  ): Promise<unknown> {
    const existing = this.entries.get(key);
    if (existing) {
      if (existing.optionSig === optionSig) {
        return existing.value;
      }
      // Option override changed (e.g. across `describe` blocks with `test.use(...)`):
      // tear down this cached worker fixture and any later fixtures that may depend on it
      // in LIFO order before re-running setup with the new option value.
      const idx = this.order.indexOf(existing);
      const stale = idx >= 0 ? this.order.splice(idx).reverse() : [existing];
      for (const item of stale) {
        this.entries.delete(item.key);
      }
      let firstErr: unknown = null;
      let hasErr = false;
      for (const item of stale) {
        try {
          await item.teardown();
        } catch (err) {
          if (!hasErr) {
            firstErr = err;
            hasErr = true;
          }
        }
      }
      if (hasErr) throw firstErr;
    }

    let resolveValue!: (v: unknown) => void;
    let rejectValue!: (err: unknown) => void;
    const valueReady = new Promise<unknown>((res, rej) => {
      resolveValue = res;
      rejectValue = rej;
    });
    let releaseUse!: () => void;
    const waitTeardown = new Promise<void>((res) => {
      releaseUse = res;
    });
    let useCalled = false;
    let teardownErr: unknown = null;
    let hasTeardownErr = false;

    const running = Promise.resolve()
      .then(() =>
        fn(
          deps,
          async (val: unknown) => {
            useCalled = true;
            resolveValue(val);
            await waitTeardown;
          },
          workerInfo as unknown as TestInfo
        )
      )
      .then(
        () => {
          if (!useCalled) {
            rejectValue(new Error(`Fixture "${name}" finished without calling use().`));
          }
        },
        (err) => {
          if (!useCalled) {
            rejectValue(err);
          } else {
            teardownErr = err;
            hasTeardownErr = true;
          }
        }
      );
    running.catch(() => {});

    const value = await valueReady;
    const entry: CachedWorkerFixture = {
      key,
      optionSig,
      name,
      value,
      teardown: async () => {
        releaseUse();
        await running;
        if (hasTeardownErr) throw teardownErr;
      },
    };
    this.entries.set(key, entry);
    this.order.push(entry);
    return value;
  }

  async teardownAll(): Promise<unknown[]> {
    const errors: unknown[] = [];
    const toTearDown = this.order.splice(0).reverse();
    this.entries.clear();
    for (const entry of toTearDown) {
      try {
        await entry.teardown();
      } catch (err) {
        errors.push(err);
      }
    }
    return errors;
  }
}

const TEST_ONLY_BUILTINS = new Set(['page', 'context', 'request']);

function isWorkerScopedFixture(
  name: string,
  defs: Record<string, RegisteredFixture>,
  visiting = new Set<string>()
): boolean {
  if (visiting.has(name)) return false;
  const def = defs[name];
  if (!def || def.isOption) return false;
  visiting.add(name);
  try {
    const layers: RegisteredFixture[] = [];
    for (let layer: RegisteredFixture | undefined = def; layer; layer = layer.parent) {
      if (layer.isOption) break;
      if (layer.fn) layers.push(layer);
    }
    if (layers.length === 0) return false;
    for (const layer of layers) {
      if (layer.scope !== 'worker') return false;
      if (layer.deps === null) return false;
      for (const dep of layer.deps) {
        if (dep === name) continue;
        if (TEST_ONLY_BUILTINS.has(dep)) return false;
        const depDef = defs[dep];
        if (depDef && !depDef.isOption && !isWorkerScopedFixture(dep, defs, visiting)) {
          return false;
        }
      }
    }
    return true;
  } finally {
    visiting.delete(name);
  }
}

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
  workerInfo: WorkerInfo,
  workerFixtures: WorkerFixtureStore,
  workerBuiltin: Record<string, unknown>,
  timeoutMs: number,
  onTimeout: (err: TestAbortedError) => void,
  useOptions: Record<string, unknown>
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
  let timedOut = false;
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
        const err = testTimeoutError(ms);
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
    workerKey?: string;
  }> = [];
  const pushLayers = (name: string) => {
    const layers: RegisteredFixture[] = [];
    for (let layer: RegisteredFixture | undefined = t.customFixtures[name]; layer; layer = layer.parent) {
      if (layer.isOption) break;
      if (layer.fn) layers.unshift(layer);
    }
    const cacheAsWorker = isWorkerScopedFixture(name, t.customFixtures);
    let chainKey = name;
    for (const def of layers) {
      if (cacheAsWorker) {
        chainKey = `${chainKey}:${(def.origin ?? def).id}`;
        steps.push({ name, def, workerKey: chainKey });
      } else {
        steps.push({ name, def });
      }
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
        fn: async (fixtures: Record<string, unknown>, use: (v: unknown) => Promise<void>) => {
          const made = await createBrowserFixtures(fixtures);
          Object.assign(resolved, made);
          await use(undefined);
        },
      } as unknown as RegisteredFixture,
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
      const { name: k, def, workerKey } = steps[idx++];
      if (workerKey) {
        try {
          // Worker-scoped fixture: use worker-level built-ins (`browser`, `playwright`, etc.)
          // layered under any already-resolved worker/option fixtures so resources created here
          // outlive individual tests.
          const workerDeps: Record<string, unknown> = { ...resolved, ...workerBuiltin };
          const optionSig = workerFixtureOptionSignature(k, t.customFixtures, resolved);
          const val = await workerFixtures.resolveLayer(
            workerKey,
            optionSig,
            k,
            def.fn!,
            workerDeps,
            workerInfo
          );
          resolved[k] = val;
        } catch (err) {
          if (primaryError === null) primaryError = err;
          return;
        }
        await invokeNext();
        return;
      }
      let used = false;
      try {
        await def.fn!(
          resolved,
          async (val: unknown) => {
            used = true;
            resolved[k] = val;
            await invokeNext();
          },
          testInfo
        );
      } catch (err) {
        if (primaryError === null) primaryError = err;
      }
      if (!used && primaryError === null) {
        primaryError = new Error(`Fixture "${k}" finished without calling use().`);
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
    body.catch(() => {});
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
      testInfo.status = timedOut
        ? 'timedOut'
        : primaryError === null
          ? 'passed'
          : isSkipped
            ? 'skipped'
            : 'failed';
      if (!skippedByCondition) {
        for (const hook of t.afterEachHooks) {
          try {
            await hook(resolved, testInfo);
          } catch (hookErr) {
            if (primaryError === null) primaryError = hookErr;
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
      if (primaryError === null) {
        primaryError = testTimeoutError(testInfo.timeout);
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
  hooks: { setup?: string | null; teardown?: string | null },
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

  const envBefore = { ...process.env };
  let returnedTeardown: unknown;
  if (hooks.setup) {
    returnedTeardown = await (await loadDefault(hooks.setup))(config);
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

  if (typeof returnedTeardown === 'function') {
    await (returnedTeardown as () => unknown)();
  }
  if (hooks.teardown) {
    await (await loadDefault(hooks.teardown))(config);
  }
}

function toRegexList(val: RegExp | RegExp[] | string | null | undefined): RegExp[] {
  if (!val) return [];
  if (typeof val === 'string') return [new RegExp(val)];
  return Array.isArray(val) ? val : [val];
}

/** The tests of a loaded spec file that this job runs: `.only`, `--grep`, `--grep-invert`, `file:line`, `--last-failed`. */
function selectTests(
  job: WorkerJob,
  config: PlayRightConfig,
  reg: SuiteRegistry,
  absFile: string,
  rawFile: string
): RegisteredTest[] {
  const baseProjectName = job.matrixCell?.baseProject ?? job.projectName;
  const projectCfg = baseProjectName
    ? config.projects?.find((p) => p.name === baseProjectName)
    : undefined;
  const grepList = job.grep
    ? [new RegExp(job.grep)]
    : toRegexList(projectCfg?.grep ?? config.grep);
  const grepInvertList = job.grepInvert
    ? [new RegExp(job.grepInvert)]
    : toRegexList(projectCfg?.grepInvert ?? config.grepInvert);
  const fileLineFilter = job.lineFilters?.[absFile] ?? job.lineFilters?.[rawFile] ?? job.lineFilter;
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
    if (grepList.length > 0 && !grepList.some((re) => re.test(fullTitle))) return false;
    if (grepInvertList.length > 0 && grepInvertList.some((re) => re.test(fullTitle))) return false;
    if (typeof fileLineFilter === 'number' && Math.abs(t.line - fileLineFilter) > 3) {
      return false;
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
  const baseProjectName = job.matrixCell?.baseProject ?? job.projectName;
  const projectCfg = baseProjectName
    ? config.projects?.find((p) => p.name === baseProjectName)
    : undefined;
  const fullyParallel = projectCfg?.fullyParallel ?? config.fullyParallel ?? false;
  let loadErrors = 0;
  for (const file of job.specFiles) {
    const absFile = path.resolve(file);
    const reg = resetRegistry(absFile);
    try {
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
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

interface WorkerRuntime {
  persistent: boolean;
  socketPath: string | null;
  client: DaemonSocketClient | null;
  warmedEngines: Set<string>;
  warnedWebkitLocale: boolean;
  configCache: Map<string, PlayRightConfig>;
  importSeq: number;
  workerFixtures: WorkerFixtureStore;
  workerContexts: BrowserContextImpl[];
  workerRequestContexts: APIRequestContextImpl[];
  workerCdpSessions: BrowserCDPSessionImpl[];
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
    workerFixtures: new WorkerFixtureStore(),
    workerContexts: [],
    workerRequestContexts: [],
    workerCdpSessions: [],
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

async function teardownWorkerResources(runtime: WorkerRuntime): Promise<void> {
  for (const cdp of runtime.workerCdpSessions.splice(0)) {
    await cdp.detach().catch(() => undefined);
  }
  await closeContexts(runtime.workerContexts.splice(0));
  for (const rc of runtime.workerRequestContexts.splice(0)) {
    await rc.dispose().catch(() => undefined);
  }
}

async function teardownWorkerScope(runtime: WorkerRuntime): Promise<unknown[]> {
  const errors = await runtime.workerFixtures.teardownAll();
  await teardownWorkerResources(runtime);
  return errors;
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
  runtime: WorkerRuntime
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

  const scopeKey = `${job.configPath ?? ''}::${job.projectName ?? ''}::${job.engineOverride ?? ''}::${job.matrixCell?.id ?? ''}`;
  const scopeErrors = await runtime.workerFixtures.ensureScope(scopeKey, () =>
    teardownWorkerResources(runtime)
  );
  const hookFailures: unknown[] = [...scopeErrors];
  if (scopeErrors.length > 0) {
    hadFailure = true;
    const msg = scopeErrors
      .map((e) => (e instanceof Error ? (e.stack ?? e.message) : String(e)))
      .join('\n');
    emitEvent({ type: 'worker_teardown_error', error: msg });
  }

  const client = await ensureRuntimeClient(runtime, job.socketPath);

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
      const engine =
        job.engineOverride ??
        job.matrixCell?.engine ??
        job.projectUse?.engine ??
        config.use?.engine ??
        'chromium';
      emitEvent({
        type: 'test_result',
        file: absFile,
        line: 0,
        title: `${path.relative(process.cwd(), absFile)}: failed to load`,
        titlePath: [],
        projectName: job.projectName ?? engine,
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

  for (const { absFile, rawFile: file, reg } of loadedSuites) {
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
    const fileConfigDir = job.configPath ? path.dirname(job.configPath) : process.cwd();
    const fileEngine: EngineName = job.engineOverride ?? fileUse.engine ?? 'chromium';
    const hookRequestContexts: APIRequestContextImpl[] = [];
    const newHookRequestContext = async (o: APIRequestNewContextOptions = {}) => {
      const jar = new CookieJar();
      const state = await loadStorageState(
        ('storageState' in o ? o.storageState : fileUse.storageState) as string | StorageStateLike | undefined,
        fileConfigDir
      );
      jar.add(state?.cookies);
      const rc = new APIRequestContextImpl({
        baseURL: 'baseURL' in o ? o.baseURL : fileUse.baseURL,
        extraHTTPHeaders: 'extraHTTPHeaders' in o ? o.extraHTTPHeaders : fileUse.extraHTTPHeaders,
        ignoreHTTPSErrors: 'ignoreHTTPSErrors' in o ? o.ignoreHTTPSErrors : fileUse.ignoreHTTPSErrors,
        cookies: jarCookieStore(jar),
        timeout: o.timeout,
      });
      hookRequestContexts.push(rc);
      return rc;
    };
    const newWorkerRequestContext = async (o: APIRequestNewContextOptions = {}) => {
      const jar = new CookieJar();
      const state = await loadStorageState(
        ('storageState' in o ? o.storageState : fileUse.storageState) as string | StorageStateLike | undefined,
        fileConfigDir
      );
      jar.add(state?.cookies);
      const rc = new APIRequestContextImpl({
        baseURL: 'baseURL' in o ? o.baseURL : fileUse.baseURL,
        extraHTTPHeaders: 'extraHTTPHeaders' in o ? o.extraHTTPHeaders : fileUse.extraHTTPHeaders,
        ignoreHTTPSErrors: 'ignoreHTTPSErrors' in o ? o.ignoreHTTPSErrors : fileUse.ignoreHTTPSErrors,
        cookies: jarCookieStore(jar),
        timeout: o.timeout,
      });
      runtime.workerRequestContexts.push(rc);
      return rc;
    };
    // Contexts made by `browser.newContext()` in `beforeAll` live until the file is done.
    const hookContexts: BrowserContextImpl[] = [];
    const hookBrowser = makeBrowser({
      client,
      socketPath: job.socketPath,
      engine: fileEngine,
      configDir: fileConfigDir,
      baseUse: () => fileUse,
      mainContext: () => null,
      extraContexts: hookContexts,
      ensureWarmed: () =>
        ensureEngineWarmed(
          runtime,
          job.socketPath,
          fileEngine,
          job.timeoutMs ?? config.timeout ?? 30_000
        ),
    });
    // Contexts made by `browser.newContext()` inside `scope: 'worker'` fixtures live until worker exit.
    const workerScopedBrowser = makeBrowser({
      client,
      socketPath: job.socketPath,
      engine: fileEngine,
      configDir: fileConfigDir,
      baseUse: () => fileUse,
      mainContext: () => null,
      extraContexts: runtime.workerContexts,
      browserCdpSessions: runtime.workerCdpSessions,
      ensureWarmed: () =>
        ensureEngineWarmed(
          runtime,
          job.socketPath,
          fileEngine,
          job.timeoutMs ?? config.timeout ?? 30_000
        ),
    });
    const workerBuiltin: Record<string, unknown> = {
      browser: workerScopedBrowser,
      playwright: { request: { newContext: newWorkerRequestContext }, selectors },
    };
    // The hooks' `request`, made on first use so that a hook that does not ask for it cannot
    // fail on it (e.g. a `storageState` file a setup has yet to write).
    let hookRequest: APIRequestContextImpl | null = null;
    const hookFixtures: Record<string, unknown> = {
      browser: hookBrowser,
      playwright: { request: { newContext: newHookRequestContext }, selectors },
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
      offline: fileUse.offline,
      geolocation: fileUse.geolocation,
      userAgent: fileUse.userAgent,
      isMobile: fileUse.isMobile,
      hasTouch: fileUse.hasTouch,
      httpCredentials: fileUse.httpCredentials,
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

    // `beforeAll` / `afterAll` run on their own budget, the test timeout, as in Playwright. A hook
    // that outlasts it fails with a clear error; one that blocks the event loop is killed by the
    // coordinator's watchdog, which is armed for the hook whether a test is in flight or not.
    const runHook = async (
      h: (fixtures: Record<string, unknown>, info: WorkerInfo) => Promise<void> | void,
      kind: 'beforeAll' | 'afterAll',
      hookTimeoutMs: number,
      customDefs?: Record<string, RegisteredFixture>
    ): Promise<void> => {
      const bounded = hookTimeoutMs > 0 && Number.isFinite(hookTimeoutMs);
      if (bounded) {
        emitEvent({ type: 'test_timeout', timeoutMs: hookTimeoutMs, resetClock: true });
      }
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        const running = (async () => {
          const wanted = fixtureParamNames(h);
          const baseHookFixtures: Record<string, unknown> = { ...hookFixtures };
          // Resolve any custom fixtures & option fixtures requested by `beforeAll`/`afterAll` (#218).
          const layers: Array<{
            name: string;
            fn: NonNullable<RegisteredFixture['fn']>;
            workerKey?: string;
          }> = [];
          let needsRequest = wanted === null || wanted.includes('request');
          if (customDefs && Object.keys(customDefs).length > 0) {
            // Seed option fixtures (`isOption: true`) from `fileUse` or option defaults.
            for (const [name, def] of Object.entries(customDefs)) {
              if (def.isOption) {
                baseHookFixtures[name] =
                  name in fileUse
                    ? (fileUse as Record<string, unknown>)[name]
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
                if (layer.isOption) break;
                const deps = layer.deps ?? runnable;
                if (layer.deps === null || deps.includes('request')) needsRequest = true;
                for (const dep of deps) {
                  if (dep !== name) visit(dep);
                }
              }
              ordered.push(name);
            };
            for (const r of roots) visit(r);
            for (const name of ordered) {
              const chain: RegisteredFixture[] = [];
              for (let layer: RegisteredFixture | undefined = customDefs[name]; layer; layer = layer.parent) {
                chain.push(layer);
              }
              chain.reverse();
              const cacheAsWorker = isWorkerScopedFixture(name, customDefs);
              let chainKey = name;
              for (const layer of chain) {
                if (layer.isOption) {
                  baseHookFixtures[name] =
                    name in fileUse
                      ? (fileUse as Record<string, unknown>)[name]
                      : layer.optionDefault;
                } else if (layer.fn) {
                  if (cacheAsWorker) {
                    chainKey = `${chainKey}:${(layer.origin ?? layer).id}`;
                    layers.push({ name, fn: layer.fn, workerKey: chainKey });
                  } else {
                    layers.push({ name, fn: layer.fn });
                  }
                }
              }
            }
          }
          if (!hookRequest && needsRequest) {
            hookRequest = await newHookRequestContext();
          }
          baseHookFixtures.request = hookRequest ?? undefined;

          const prevAttr = getTestIdAttribute();
          const appliedFileAttr = fileUse.testIdAttribute;
          if (appliedFileAttr) {
            selectors.setTestIdAttribute(appliedFileAttr);
          }
          const invokeLayer = async (idx: number): Promise<void> => {
            if (idx >= layers.length) {
              await h(baseHookFixtures, workerInfo);
              return;
            }
            const { name, fn, workerKey } = layers[idx];
            if (workerKey) {
              const workerDeps: Record<string, unknown> = {
                ...baseHookFixtures,
                ...workerBuiltin,
              };
              const optionSig = workerFixtureOptionSignature(
                name,
                customDefs ?? {},
                baseHookFixtures
              );
              baseHookFixtures[name] = await runtime.workerFixtures.resolveLayer(
                workerKey,
                optionSig,
                name,
                fn,
                workerDeps,
                workerInfo
              );
              await invokeLayer(idx + 1);
              return;
            }
            let useCalled = false;
            let innerErr: unknown = null;
            let hasInnerErr = false;
            await fn(
              baseHookFixtures,
              async (val: unknown) => {
                useCalled = true;
                baseHookFixtures[name] = val;
                try {
                  await invokeLayer(idx + 1);
                } catch (e) {
                  innerErr = e;
                  hasInnerErr = true;
                }
              },
              workerInfo as unknown as TestInfo
            );
            if (!useCalled) {
              await invokeLayer(idx + 1);
            }
            if (hasInnerErr) throw innerErr;
          };
          try {
            await invokeLayer(0);
          } finally {
            if (appliedFileAttr && getTestIdAttribute() === appliedFileAttr) {
              selectors.setTestIdAttribute(prevAttr);
            }
          }
        })();
        if (!bounded) return await running;
        running.catch(() => {});
        const expired = new Promise<never>((_, reject) => {
          timer = setTimeout(
            () =>
              reject(
                new Error(`Test timeout of ${hookTimeoutMs}ms exceeded while running "${kind}" hook.`)
              ),
            hookTimeoutMs
          );
        });
        await Promise.race([running, expired]);
      } finally {
        if (timer) clearTimeout(timer);
        if (bounded) emitEvent({ type: 'test_timeout', timeoutMs: 0 });
      }
    };

      const closeScopesDownTo = async (targetLen: number, hookTimeoutMs: number): Promise<void> => {
        while (activeScopes.length > targetLen) {
          const closing = activeScopes.pop()!;
          const customDefs = scopeCustomFixtures.get(closing.id);
          scopeCustomFixtures.delete(closing.id);
          const beforeAllAlreadyFailed = failedScopeErrors.has(closing.id);
          for (const h of closing.afterAllHooks) {
            try {
              await runHook(h, 'afterAll', hookTimeoutMs, customDefs);
            } catch (hookErr) {
              // When `beforeAll` already failed and reported the scope failure, don't let a
              // cascading `afterAll` cleanup error (e.g. `devServer.stop()` on undefined) crash
              // the worker process (#219).
              if (!beforeAllAlreadyFailed) {
                hookFailures.push(hookErr);
              }
            }
          }
        }
      };

      // Serial groups whose test failed: the rest of the group is skipped, as in Playwright.
      const failedSerial = new Set<number>();
      const filePrevTestIdAttr = getTestIdAttribute();
      try {
        for (const t of selected) {
          const useOpts: PlayRightUseOptions = {
            ...(config.use ?? {}),
            ...(job.projectUse ?? {}),
            ...t.useOptions,
            ...matrixUse,
          };
          if (serverOrigin && useOpts.baseURL) {
            useOpts.baseURL = resolveBaseURL(useOpts.baseURL, serverOrigin);
          }
          const engine = job.engineOverride ?? job.matrixCell?.engine ?? useOpts.engine ?? 'chromium';
          const projectName = job.projectName ?? engine;

          if (t.skip || (t.serialScopeId !== undefined && failedSerial.has(t.serialScopeId))) {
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

          const testTimeoutMs = (t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30_000) * (t.slow ? 3 : 1);
          const maxAttempts = 1 + (t.retries ?? job.retries ?? config.retries ?? 0);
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

          // The previous group's afterAll runs before this test begins, so that a hook that hangs
          // is not blamed on this test, nor takes one of its attempts.
          let commonLen = 0;
          while (
            commonLen < activeScopes.length &&
            commonLen < t.scopes.length &&
            activeScopes[commonLen].id === t.scopes[commonLen].id
          ) {
            commonLen++;
          }
          await closeScopesDownTo(commonLen, testTimeoutMs);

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

          let scopeBeforeAllErr: unknown = null;
          // As in Playwright, a failed `beforeAll` fails the test that ran it; the other tests
          // of its group are skipped.
          let beforeAllFailedHere = false;
          for (let i = 0; i < commonLen; i++) {
            if (failedScopeErrors.has(t.scopes[i].id)) {
              scopeBeforeAllErr = failedScopeErrors.get(t.scopes[i].id);
              break;
            }
          }

          for (let i = commonLen; i < t.scopes.length; i++) {
            const entering = t.scopes[i];
            activeScopes.push(entering);
            if (t.customFixtures && Object.keys(t.customFixtures).length > 0) {
              scopeCustomFixtures.set(entering.id, t.customFixtures);
            }
            if (scopeBeforeAllErr === null) {
              for (const h of entering.beforeAllHooks) {
                try {
                  await runHook(h, 'beforeAll', testTimeoutMs, t.customFixtures);
                } catch (hookErr) {
                  scopeBeforeAllErr = hookErr;
                  beforeAllFailedHere = true;
                  failedScopeErrors.set(entering.id, hookErr);
                  break;
                }
              }
            } else {
              failedScopeErrors.set(entering.id, scopeBeforeAllErr);
            }
          }

          if (scopeBeforeAllErr !== null && !beforeAllFailedHere) {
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
          if (scopeBeforeAllErr !== null) {
            hadFailure = true;
            if (t.serialScopeId !== undefined) failedSerial.add(t.serialScopeId);
            const errMsg =
              scopeBeforeAllErr instanceof Error
                ? scopeBeforeAllErr.message
                : String(scopeBeforeAllErr);
            emitEvent({
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'failed',
              durationMs: 0,
              errorMessage: errMsg,
              telemetryEvents: [],
            });
            continue;
          }

          const selectedFixtures = selectFixtures(t);
          // Strictly lazy engine warm-up: only warm when the test (or its fixtures/hooks)
          // actually requests `page`, `context`, or `browser`.
          if (selectedFixtures.needsBrowserContext || selectedFixtures.needsBrowser) {
            await ensureEngineWarmed(runtime, job.socketPath, engine, testTimeoutMs);
          }

          let finalEvent: TestResultEvent | null = null;

          for (let attempt = resumed?.attempt ?? 0; attempt < maxAttempts; attempt++) {
            const started = Date.now();
            const slugParts = [path.basename(absFile, '.ts'), ...t.titlePath, projectName];
            if (attempt > 0) slugParts.push(`retry${attempt}`);
            // As in Playwright, each repetition has its own directory (the suffix is never cut).
            const repeatSuffix = job.repeatEachIndex ? `-repeat${job.repeatEachIndex}` : '';
            const outputDir = path.join(job.resultsDir, slugify(slugParts) + repeatSuffix);
            const baseProjectName = job.matrixCell?.baseProject ?? job.projectName;
            const projectCfg = baseProjectName
              ? config.projects?.find((p) => p.name === baseProjectName)
              : undefined;
            const snapshotPathTemplate =
              projectCfg?.snapshotPathTemplate ?? config.snapshotPathTemplate;
            const resolvedTestDir = config.testDir
              ? path.resolve(fileConfigDir, config.testDir)
              : fileConfigDir;
            const rawSnapshotDir =
              projectCfg?.snapshotDir ?? config.snapshotDir ?? useOpts.snapshotDir;
            const resolvedSnapshotDir = rawSnapshotDir
              ? path.resolve(fileConfigDir, rawSnapshotDir)
              : resolvedTestDir;
            const testInfo: TestInfo = {
              title: t.title,
              titlePath: t.titlePath,
              file: absFile,
              line: t.line,
              retry: attempt,
              projectName,
              project: { name: projectName, use: { ...useOpts } },
              ...(job.matrixCell ? { matrixCell: { ...job.matrixCell } } : {}),
              workerIndex: job.workerIndex ?? 0,
              parallelIndex: job.parallelIndex ?? 0,
              repeatEachIndex: job.repeatEachIndex ?? 0,
              outputDir,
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
              timeout: t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30_000,
              expectedStatus: 'passed',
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
                ensureWarmed: () => ensureEngineWarmed(runtime, job.socketPath, engine, testTimeoutMs),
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

              const effectiveTimeout = (t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30_000) * (t.slow ? 3 : 1);
              // A `test.slow()` inside the body must not triple it a second time.
              if (t.slow) (testInfo as TestInfo & { __slowApplied?: boolean }).__slowApplied = true;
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
                  offline: useOpts.offline,
                  geolocation: useOpts.geolocation,
                  userAgent: useOpts.userAgent,
                  isMobile: useOpts.isMobile,
                  hasTouch: useOpts.hasTouch,
                  httpCredentials: useOpts.httpCredentials,
                  javaScriptEnabled: useOpts.javaScriptEnabled,
                  recordHar: useOpts.recordHar,
                  trace: useOpts.trace,
                  video: useOpts.video,
                  mock: useOpts.mock,
                },
                testInfo,
                workerInfo,
                runtime.workerFixtures,
                workerBuiltin,
                effectiveTimeout,
                (err) => {
                  const ids = new Set<string>();
                  if (sessionId) ids.add(sessionId);
                  for (const c of [...(mainContext ? [mainContext] : []), ...extraContexts]) {
                    for (const p of c.pages()) ids.add((p as PageImpl).sessionId);
                  }
                  abortRunningTest(err, [...ids]);
                },
                useOpts as Record<string, unknown>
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
                const relResp = await client.send(
                  sessionId,
                  'release_test_context',
                  { capture_failure_snap: failureSomPath },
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
            const rpcErr =
              failedErr instanceof PlayRightRpcError ||
              (typeof failedErr === 'object' &&
                failedErr !== null &&
                (failedErr as { name?: string }).name === 'PlayRightRpcError')
                ? (failedErr as PlayRightRpcError)
                : null;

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
            emitEvent(finalEvent);
            if (finalEvent.status === 'failed') {
              hadFailure = true;
              if (t.serialScopeId !== undefined) {
                failedSerial.add(t.serialScopeId);
              }
            }
          }
        }
      } finally {
        await closeScopesDownTo(0, job.timeoutMs ?? config.timeout ?? 30_000);
        selectors.setTestIdAttribute(filePrevTestIdAttr);
        await closeContexts(hookContexts);
        for (const rc of hookRequestContexts) await rc.dispose();
      }
      emitEvent({ type: 'file_done', file });
    }
    if (hookFailures.length > 0) {
      throw hookFailures[0];
    }
    return { hadFailure };
}

async function runPersistentLoop(runtime: WorkerRuntime): Promise<void> {
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  try {
    for await (const rawLine of rl) {
      const line = rawLine.trim();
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
          const { hadFailure } = await executeJob(msg.job, runtime);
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
  // A timed-out test body cannot be cancelled; whatever it throws later must not take the
  // rest of the file down with it.
  process.on('unhandledRejection', (reason) => {
    // A timed-out body that was not awaiting its calls: expected, and already reported.
    if (isTestAbortedError(reason)) return;
    console.error(reason);
    process.exit(1);
  });

  const rawJob = process.env.PLAYRIGHT_WORKER_JOB;
  const persistent = process.env.PLAYRIGHT_WORKER_PERSISTENT === '1' && !rawJob;
  const runtime = createWorkerRuntime(persistent);

  try {
    if (persistent) {
      await runPersistentLoop(runtime);
      const teardownErrors = await teardownWorkerScope(runtime);
      if (teardownErrors.length > 0) {
        const msg = teardownErrors
          .map((err) => (err instanceof Error ? (err.stack ?? err.message) : String(err)))
          .join('\n');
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
    const teardownErrors = await teardownWorkerScope(runtime);
    if (hasJobErr) throw jobErr;
    if (teardownErrors.length > 0) throw teardownErrors[0];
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
