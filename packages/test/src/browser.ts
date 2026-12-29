import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { APIRequestContextImpl, contextCookieStore } from './apiRequest.ts';
import { BrowserContextImpl } from './browserContext.ts';
import { BrowserCDPSessionImpl } from './cdpSession.ts';
import { SimpleEventEmitter } from './utils.ts';
import { DaemonSocketClient, PlayRightRpcError, raceTestAbort } from './ipc.ts';
import { viewportOf } from './networkTypes.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import { PageImpl } from './page.ts';
import type {
  AddCookieInput,
  Browser,
  BrowserTracingOptions,
  BrowserType,
  CDPSession,
  EngineName,
  LaunchOptions,
  NewContextOptions,
  Page,
  PlayRightUseOptions,
  RecordVideoOptions,
} from './types.ts';
import { getCachedBrowserVersion, setCachedBrowserVersion } from './warmup.ts';

const ACTIVE_SOCKET_KEY = Symbol.for('playright.activeSocketPath');

export function setActiveDaemonSocketPath(socketPath: string | undefined): void {
  const g = globalThis as Record<symbol, unknown>;
  if (socketPath) g[ACTIVE_SOCKET_KEY] = socketPath;
  else delete g[ACTIVE_SOCKET_KEY];
}

export function getActiveDaemonSocketPath(): string | undefined {
  const val = (globalThis as Record<symbol, unknown>)[ACTIVE_SOCKET_KEY];
  return typeof val === 'string' && val.length > 0 ? val : undefined;
}

export interface StorageStateLike {
  cookies?: unknown[];
  origins?: Array<{
    origin?: string;
    localStorage?: Array<{ name: string; value: string }>;
    indexedDB?: unknown[];
  }>;
}

/** Reads a `storageState` option: a path (relative to the config's directory) or an object. */
export async function loadStorageState(
  state: string | StorageStateLike | undefined,
  configDir: string
): Promise<StorageStateLike | undefined> {
  if (state === undefined || state === null) return undefined;
  if (typeof state === 'string') {
    return JSON.parse(await fs.readFile(path.resolve(configDir, state), 'utf8')) as StorageStateLike;
  }
  return state;
}

/**
 * Resolves the target PlayRight engine from explicit `engine` or Playwright's
 * `defaultBrowserType` (from `devices[...]` presets), rejecting `'firefox'` (and any
 * other unsupported engine) with a clear `UnsupportedByEngine` error.
 */
export function resolveContextEngine(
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

export function resolveEngine(
  explicitOverride: EngineName | null | undefined,
  useOpts?: { engine?: EngineName; defaultBrowserType?: string } | null
): EngineName {
  if (explicitOverride) return explicitOverride;
  return resolveContextEngine('chromium', useOpts);
}

/** Leases a browser context from the daemon with the test's options and seeds its storage. */
export async function leaseBrowserContext(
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
    const rawState = await loadStorageState(
      useOpts.storageState as string | StorageStateLike | undefined,
      configDir
    );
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
          ...(Array.isArray(o.indexedDB) && o.indexedDB.length > 0
            ? { indexedDB: o.indexedDB }
            : {}),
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

export async function closeContexts(contexts: BrowserContextImpl[]): Promise<void> {
  for (const c of contexts) {
    try {
      await c.close();
    } catch {
      // Best-effort cleanup
    }
  }
}

/**
 * The `browser` fixture and standalone `chromium.launch()` / `webkit.launch()` handle.
 * `newContext()` leases a context over `baseUse()`, and `close()` releases only resources
 * owned by this `Browser` instance (never shutting down the shared `playrightd`).
 */
export function makeBrowser(args: {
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
  ownClient?: boolean;
  browserType?: BrowserType;
  initialVersion?: string;
}): Browser {
  let tracingPath: string | null = null;
  let connected = true;
  let cachedVersion = args.initialVersion ?? '';
  const emitter = new SimpleEventEmitter();
  const resolvedBrowserType: BrowserType =
    args.browserType ??
    (args.engine === 'webkit'
      ? webkit
      : args.engine === 'chromium'
        ? chromium
        : makeBrowserType(args.engine));

  const browser: Browser = {
    newContext: async (o: NewContextOptions = {}) => {
      assertSupportedOptions('browser.newContext', o);
      if (!connected) {
        throw new Error('browser.newContext: Target page, context or browser has been closed');
      }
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
          const rel = await args.client.send(
            extra.sessionId,
            'release_test_context',
            {},
            { privileged: true }
          );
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
    browserType: () => resolvedBrowserType,
    version: () => getCachedBrowserVersion(args.engine) || cachedVersion,
    isConnected: () => connected,
    close: async () => {
      if (!connected) return;
      connected = false;
      if (args.browserTracingState?.active) {
        args.browserTracingState.active = false;
        await args.client
          .send('default', 'browser_stop_tracing', { engine: args.engine }, { privileged: true })
          .catch(() => undefined);
      }
      if (args.browserCdpSessions && args.browserCdpSessions.length > 0) {
        const sessions = [...args.browserCdpSessions];
        args.browserCdpSessions.length = 0;
        for (const s of sessions) {
          await s.detach().catch(() => undefined);
        }
      }
      const toClose = [...args.extraContexts];
      for (const c of toClose) {
        if (!c.isClosed()) {
          await c.close().catch(() => undefined);
        }
      }
      if (args.ownClient) {
        args.client.close();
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

const WEBKIT_UNSUPPORTED_LAUNCH_OPTS = [
  'channel',
  'executablePath',
  'args',
  'devtools',
  'ignoreDefaultArgs',
  'proxy',
  'env',
] as const;

const MAX_TIMER_MS = 2_147_483_647;

function verifyLocalSocketOwnership(
  socketPath: string,
  opts?: { requireExists?: boolean }
): void {
  let st: fsSync.Stats;
  try {
    st = fsSync.lstatSync(socketPath);
  } catch (err) {
    if ((err as NodeJS.ErrnoException)?.code === 'ENOENT' && !opts?.requireExists) {
      return;
    }
    throw err;
  }
  if (st.isSymbolicLink() || !st.isSocket()) {
    throw new Error(
      `PlayRight: refusing to connect to non-socket or symlink path "${socketPath}"`
    );
  }
  if (typeof process.getuid === 'function' && st.uid !== process.getuid()) {
    throw new Error(
      `PlayRight: refusing to connect to daemon socket "${socketPath}" owned by uid ${st.uid} (expected ${process.getuid()})`
    );
  }
}

function buildColdStartEnv(options: LaunchOptions, runtimeDir?: string): NodeJS.ProcessEnv {
  const childEnv: NodeJS.ProcessEnv = { ...process.env };
  if (runtimeDir) {
    childEnv.PLAYRIGHT_RUNTIME_DIR = runtimeDir;
  }
  if (options.headless === false || options.devtools === true) {
    childEnv.PLAYRIGHT_HEADED = '1';
  }
  if (options.channel) {
    childEnv.PLAYRIGHT_CHROME_CHANNEL = options.channel;
  }
  if (options.executablePath) {
    childEnv.PLAYRIGHT_CHROME_PATH = options.executablePath;
  }
  const launchPayload: Record<string, unknown> = {};
  if (options.args !== undefined) launchPayload.args = options.args;
  if (options.channel !== undefined) launchPayload.channel = options.channel;
  if (options.executablePath !== undefined) launchPayload.executablePath = options.executablePath;
  if (options.headless !== undefined) launchPayload.headless = options.headless;
  if (options.devtools !== undefined) launchPayload.devtools = options.devtools;
  if (options.env !== undefined) launchPayload.env = options.env;
  if (options.ignoreDefaultArgs !== undefined) {
    launchPayload.ignoreDefaultArgs = options.ignoreDefaultArgs;
  }
  if (Object.keys(launchPayload).length > 0) {
    childEnv.PLAYRIGHT_LAUNCH_OPTIONS_JSON = JSON.stringify(launchPayload);
  }
  return childEnv;
}

export function warnWarmDaemonLaunchMismatch(
  options: LaunchOptions,
  launchInfo: Record<string, unknown> | undefined
): void {
  if (!launchInfo) return;
  const diffs: string[] = [];
  if (options.headless !== undefined || options.devtools === true) {
    const wantHeadless = options.headless !== false && options.devtools !== true;
    if (typeof launchInfo.headless === 'boolean' && launchInfo.headless !== wantHeadless) {
      diffs.push(`headless=${String(wantHeadless)}`);
    }
  }
  if (options.channel !== undefined && launchInfo.channel !== options.channel) {
    diffs.push(`channel=${JSON.stringify(options.channel)}`);
  }
  if (options.executablePath !== undefined && launchInfo.executable_path !== options.executablePath) {
    diffs.push(`executablePath=${JSON.stringify(options.executablePath)}`);
  }
  if (options.devtools !== undefined && Boolean(launchInfo.devtools) !== Boolean(options.devtools)) {
    diffs.push(`devtools=${String(options.devtools)}`);
  }
  if (options.args !== undefined) {
    const currentArgs = Array.isArray(launchInfo.args) ? launchInfo.args : [];
    if (JSON.stringify(currentArgs) !== JSON.stringify(options.args)) {
      diffs.push('args');
    }
  }
  if (options.ignoreDefaultArgs !== undefined) {
    const daemonHasIgnore = Boolean(launchInfo.has_ignore_default_args);
    if (typeof options.ignoreDefaultArgs === 'boolean') {
      if (options.ignoreDefaultArgs !== daemonHasIgnore) {
        diffs.push('ignoreDefaultArgs');
      }
    } else if (Array.isArray(options.ignoreDefaultArgs)) {
      if (options.ignoreDefaultArgs.length > 0 || daemonHasIgnore) {
        diffs.push('ignoreDefaultArgs');
      }
    }
  }
  if (options.env !== undefined && Object.keys(options.env).length > 0) {
    diffs.push('env');
  }
  if (diffs.length > 0) {
    console.error(
      `[playright] warning: reusing already-running playrightd; launch options (${diffs.join(', ')}) ` +
        `differ from the running daemon. Run \`playright daemon stop\` to restart with new launch options.`
    );
  }
}

async function spawnDaemonStart(
  options: LaunchOptions,
  runtimeDir: string | undefined,
  timeoutMs: number | undefined
): Promise<void> {
  // @ts-expect-error -- JS helper shipped under ../bin/resolveBinary.mjs
  const { resolveBinaryPath } = (await import('../bin/resolveBinary.mjs')) as {
    resolveBinaryPath(): Promise<string>;
  };
  const binPath = await resolveBinaryPath();
  const childEnv = buildColdStartEnv(options, runtimeDir);

  await new Promise<void>((resolve, reject) => {
    const child = spawn(binPath, ['daemon', 'start'], {
      stdio: ['ignore', 'ignore', 'pipe'],
      env: childEnv,
    });
    let stderr = '';
    child.stderr?.setEncoding('utf8');
    child.stderr?.on('data', (chunk: string) => {
      if (stderr.length < 4096) stderr += chunk;
    });
    let settled = false;
    const boundedMs =
      timeoutMs !== undefined ? Math.min(Math.ceil(timeoutMs), MAX_TIMER_MS) : undefined;
    const timer =
      boundedMs !== undefined
        ? setTimeout(() => {
            if (settled) return;
            settled = true;
            try {
              child.kill('SIGTERM');
            } catch {
              // already exited
            }
            reject(new Error(`playright daemon start timed out after ${boundedMs}ms`));
          }, boundedMs)
        : undefined;
    const finish = (err?: Error) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      if (err) reject(err);
      else resolve();
    };
    child.on('error', (err) => finish(new Error(`Failed to spawn ${binPath} daemon start: ${err.message}`)));
    child.on('close', (code) => {
      if (code === 0) finish();
      else {
        const detail = stderr.trim();
        finish(
          new Error(
            `playright daemon start exited with code ${code}${detail ? `: ${detail}` : ''}`
          )
        );
      }
    });
  });
}

async function launchStandaloneBrowser(
  engine: 'chromium' | 'webkit' | 'firefox',
  browserType: BrowserType,
  options: LaunchOptions = {}
): Promise<Browser> {
  if (engine === 'firefox') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        'UnsupportedByEngine: firefox.launch() is not supported by PlayRight yet (see issue #86). Use chromium.launch() or webkit.launch().',
      retryable: false,
    });
  }
  assertSupportedOptions('browserType.launch', options);
  if (engine === 'webkit') {
    for (const key of WEBKIT_UNSUPPORTED_LAUNCH_OPTS) {
      if ((options as Record<string, unknown>)[key] !== undefined) {
        throw new PlayRightRpcError({
          code: 'UnsupportedByEngine',
          message: `UnsupportedByEngine: webkit.launch() does not support Chromium-only option "${key}".`,
          retryable: false,
        });
      }
    }
  }
  if (
    options.executablePath !== undefined &&
    (typeof options.executablePath !== 'string' || !fsSync.existsSync(options.executablePath))
  ) {
    throw new Error(
      `PlayRight: browserType.launch() executablePath does not exist: ${String(options.executablePath)}`
    );
  }
  let timeoutMs: number | undefined = 30_000;
  if (options.timeout !== undefined) {
    if (
      typeof options.timeout !== 'number' ||
      !Number.isFinite(options.timeout) ||
      options.timeout < 0
    ) {
      throw new Error(
        `PlayRight: browserType.launch() timeout must be a non-negative finite number, got ${String(options.timeout)}`
      );
    }
    timeoutMs = options.timeout === 0 ? undefined : Math.min(Math.ceil(options.timeout), MAX_TIMER_MS);
  }

  const remoteConfigured = Boolean(process.env.PLAYRIGHT_REMOTE?.trim());
  const explicitSocket = process.env.PLAYRIGHT_SOCKET?.trim();
  const activeSocket = getActiveDaemonSocketPath();
  const runtimeDir = process.env.PLAYRIGHT_RUNTIME_DIR?.trim() || path.join(os.homedir(), '.playright');
  const socketPath = remoteConfigured
    ? ''
    : explicitSocket || activeSocket || path.join(runtimeDir, 'playrightd.sock');

  // Verify local socket ownership BEFORE constructing DaemonSocketClient so failed checks
  // never register or leak a client handle.
  if (!remoteConfigured) {
    verifyLocalSocketOwnership(socketPath, { requireExists: Boolean(explicitSocket) });
  }

  const client = new DaemonSocketClient(socketPath);
  let statusResp;
  if (remoteConfigured || explicitSocket) {
    // Remote TCP daemon or explicit PLAYRIGHT_SOCKET: never auto-spawn a local daemon.
    try {
      statusResp = await client.send('default', 'status', undefined, { timeoutMs });
    } catch (err) {
      client.close();
      throw err;
    }
  } else {
    try {
      statusResp = await client.send('default', 'status', undefined, { timeoutMs });
    } catch (err) {
      client.close();
      const code = (err as NodeJS.ErrnoException)?.code;
      const msg = err instanceof Error ? err.message : String(err);
      const isConnectMiss =
        code === 'ENOENT' ||
        code === 'ECONNREFUSED' ||
        code === 'ECONNRESET' ||
        /\b(?:ENOENT|ECONNREFUSED|ECONNRESET)\b/.test(msg);
      if (!isConnectMiss) {
        throw err;
      }
      await spawnDaemonStart(options, activeSocket ? path.dirname(activeSocket) : runtimeDir, timeoutMs);
      verifyLocalSocketOwnership(socketPath, { requireExists: true });
      const freshClient = new DaemonSocketClient(socketPath);
      return await finishStandaloneLaunch(engine, browserType, freshClient, socketPath, options, timeoutMs, undefined);
    }
  }

  const launchInfo = (
    statusResp.data?.payload as { launch_info?: Record<string, unknown> } | undefined
  )?.launch_info;
  warnWarmDaemonLaunchMismatch(options, launchInfo);
  return await finishStandaloneLaunch(engine, browserType, client, socketPath, options, timeoutMs, launchInfo);
}

async function finishStandaloneLaunch(
  engine: 'chromium' | 'webkit',
  browserType: BrowserType,
  client: DaemonSocketClient,
  socketPath: string,
  options: LaunchOptions,
  timeoutMs: number | undefined,
  _launchInfo: Record<string, unknown> | undefined
): Promise<Browser> {
  // Fail-fast engine warm-up: validate engine availability (e.g. WebKit on Linux rejects with
  // UnsupportedByEngine) and populate `browser.version()` before returning the Browser handle.
  let initialVersion = '';
  try {
    const leaseResp = await client.send(
      'default',
      'lease_test_context',
      {
        engine,
        ...(options.proxy ? { proxy: options.proxy } : {}),
      },
      { privileged: true, timeoutMs }
    );
    const leased = leaseResp.data?.payload as
      | { session_id?: string; browser_version?: string | null }
      | undefined;
    if (leased?.browser_version) {
      initialVersion = leased.browser_version;
      setCachedBrowserVersion(engine, leased.browser_version);
    }
    if (leased?.session_id) {
      await client
        .send(leased.session_id, 'release_test_context', {}, { privileged: true, timeoutMs })
        .catch(() => undefined);
    }
  } catch (err) {
    client.close();
    throw err;
  }

  const baseUseOpts: PlayRightUseOptions = {
    ...(options.proxy ? { proxy: options.proxy } : {}),
    ...(options.slowMo !== undefined ? { launchOptions: { slowMo: options.slowMo } } : {}),
  };

  return makeBrowser({
    client,
    socketPath,
    engine,
    configDir: process.cwd(),
    baseUse: () => baseUseOpts,
    mainContext: () => null,
    extraContexts: [],
    browserCdpSessions: [],
    browserTracingState: { active: false },
    ownClient: true,
    browserType,
    initialVersion,
  });
}

function makeBrowserType(engine: EngineName | 'firefox'): BrowserType {
  const unsupported = (method: string) => () =>
    Promise.reject(
      new Error(
        `PlayRight manages browsers via its daemon; ${engine}.${method}() is not supported directly.`
      )
    );
  const bt: BrowserType = {
    name: () => engine,
    launch: (options?: LaunchOptions) => {
      if (engine === 'chromium' || engine === 'webkit' || engine === 'firefox') {
        return launchStandaloneBrowser(engine, bt, options);
      }
      return Promise.reject(
        new PlayRightRpcError({
          code: 'UnsupportedByEngine',
          message: `UnsupportedByEngine: ${engine}.launch() is not supported directly.`,
          retryable: false,
        })
      );
    },
    connect: unsupported('connect'),
    connectOverCDP: unsupported('connectOverCDP'),
    executablePath: () => '',
  };
  return bt;
}

export const chromium: BrowserType = makeBrowserType('chromium');
export const webkit: BrowserType = makeBrowserType('webkit');
export const firefox: BrowserType = makeBrowserType('firefox');
