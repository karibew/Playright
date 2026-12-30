import { spawn, type ChildProcess } from 'node:child_process';
import { randomBytes, randomUUID, timingSafeEqual } from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import {
  APIRequestContextImpl,
  buildRequestContextInit,
  contextCookieStore,
} from './apiRequest.ts';
import { BrowserContextImpl } from './browserContext.ts';
import { BrowserCDPSessionImpl } from './cdpSession.ts';
import { SimpleEventEmitter } from './utils.ts';
import {
  DaemonSocketClient,
  PlayRightRpcError,
  TimeoutError,
  parseRemoteEndpoint,
  raceTestAbort,
  registerDaemonEndpoint,
  unregisterDaemonEndpoint,
} from './ipc.ts';
import { viewportOf } from './networkTypes.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import { PageImpl } from './page.ts';
import type {
  AddCookieInput,
  AsyncDisposableCompat,
  Browser,
  BrowserContext,
  BrowserServer,
  BrowserTracingOptions,
  BrowserType,
  CDPSession,
  ChildProcessLike,
  ConnectOptions,
  ConnectOverCDPOptions,
  EngineName,
  LaunchOptions,
  LaunchPersistentContextOptions,
  LaunchServerOptions,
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

function assertNoBrowserClientCertificates(clientCertificates: unknown): void {
  if (clientCertificates === undefined) return;
  if (!Array.isArray(clientCertificates)) {
    throw new Error('browser.newContext: clientCertificates must be an array');
  }
  if (clientCertificates.length > 0) {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        'UnsupportedByEngine: clientCertificates is not supported for browser contexts on Chromium ' +
        '(stock CDP has no per-context mTLS API) or WebKit (macOS WKWebView requires OS Keychain). ' +
        'Use request.newContext({ clientCertificates }) for API mTLS tests.',
      retryable: false,
    });
  }
}

/** Leases a browser context from the daemon with the test's options and seeds its storage. */
export async function leaseBrowserContext(
  client: DaemonSocketClient,
  socketPath: string,
  engine: EngineName,
  useOpts: PlayRightUseOptions,
  configDir: string,
  recordVideo?: RecordVideoOptions,
  extraLeaseOpts?: {
    useDefaultContext?: boolean;
    noViewport?: boolean;
    timeoutMs?: number;
  }
): Promise<{ sessionId: string; page: PageImpl; context: BrowserContextImpl }> {
  assertNoBrowserClientCertificates(useOpts.clientCertificates);
  const noViewport = Boolean(extraLeaseOpts?.noViewport || useOpts.viewport === null);
  const rawLease = client.send(
    'default',
    'lease_test_context',
    {
      engine,
      viewport:
        !noViewport && useOpts.viewport
          ? {
              width: useOpts.viewport.width,
              height: useOpts.viewport.height,
              device_scale_factor: useOpts.deviceScaleFactor ?? 1.0,
            }
          : undefined,
      ...(extraLeaseOpts?.useDefaultContext ? { use_default_context: true } : {}),
      ...(noViewport ? { no_viewport: true } : {}),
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
      bypass_csp: !!useOpts.bypassCSP,
      ...(useOpts.serviceWorkers !== undefined
        ? { service_workers: useOpts.serviceWorkers }
        : {}),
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
    {
      privileged: true,
      ...(extraLeaseOpts?.timeoutMs !== undefined ? { timeoutMs: extraLeaseOpts.timeoutMs } : {}),
    }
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
    viewport: noViewport ? null : viewportOf(leased.viewport),
    actionTimeout: useOpts.actionTimeout,
    navigationTimeout: useOpts.navigationTimeout,
    settleMode: useOpts.settleMode,
    videoPath: leased.video_path ?? null,
    slowMo: useOpts.launchOptions?.slowMo,
    strictSelectors: !!useOpts.strictSelectors,
  });
  const context = new BrowserContextImpl(page);
  context.engineName = engine;
  try {
    // `context.request` / `page.request`: the context's own cookies, as in Playwright.
    const requestInit = await buildRequestContextInit(
      {},
      useOpts,
      configDir,
      contextCookieStore(context)
    );
    context.request = new APIRequestContextImpl(requestInit);
    if (useOpts.recordHar) {
      await context.startHarRecording(useOpts.recordHar, configDir);
    }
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
  discoveredContexts?: BrowserContextImpl[];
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
  onClose?: () => Promise<void>;
  onRemoteDisconnectSetup?: (triggerDisconnect: () => void) => void;
}): Browser {
  let tracingPath: string | null = null;
  let connected = true;
  let closingPromise: Promise<void> | null = null;
  let disconnectedEmitted = false;
  let cachedVersion = args.initialVersion ?? '';
  const emitter = new SimpleEventEmitter();
  const resolvedBrowserType: BrowserType =
    args.browserType ??
    (args.engine === 'webkit'
      ? webkit
      : args.engine === 'chromium'
        ? chromium
        : makeBrowserType(args.engine));

  const emitDisconnectedOnce = () => {
    if (disconnectedEmitted) return;
    disconnectedEmitted = true;
    emitter.emitEvent('disconnected', [browser]);
  };

  const browser: Browser = {
    newContext: async (o: NewContextOptions = {}) => {
      if (o && typeof o === 'object' && 'clientCertificates' in o) {
        assertNoBrowserClientCertificates(o.clientCertificates);
      }
      const guardOpts =
        o && typeof o === 'object' && 'clientCertificates' in o
          ? (() => {
              const copy: Record<string, unknown> = {};
              const rec = o as Record<string, unknown>;
              const keys = new Set<string>(Object.keys(rec));
              for (const k in rec) keys.add(k);
              for (const k of keys) {
                if (k === 'clientCertificates') continue;
                Object.defineProperty(copy, k, {
                  value: rec[k],
                  enumerable: true,
                  configurable: true,
                  writable: true,
                });
              }
              return copy;
            })()
          : o;
      assertSupportedOptions('browser.newContext', guardOpts);
      if (!connected || closingPromise) {
        throw new Error('browser.newContext: Target page, context or browser has been closed');
      }
      if (args.engineError && !o.engine && o.defaultBrowserType === undefined) {
        throw args.engineError;
      }
      const contextEngine = resolveContextEngine(args.engine, o);
      if (args.ensureWarmed) await args.ensureWarmed(contextEngine);
      if (!connected || closingPromise) {
        throw new Error('browser.newContext: Target page, context or browser has been closed');
      }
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
      if (!connected || closingPromise) {
        await extra.context.close().catch(() => undefined);
        await args.client
          .send(extra.sessionId, 'release_test_context', {}, { privileged: true })
          .catch(() => undefined);
        throw new Error('browser.newContext: Target page, context or browser has been closed');
      }
      extra.context.setBrowser(browser);
      extra.context.deferPrimaryPage();
      extra.context.onClose(async () => {
        const idx = args.extraContexts.indexOf(extra.context);
        if (idx >= 0) args.extraContexts.splice(idx, 1);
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
    newPage: async (o?: NewContextOptions) => {
      const ctx = await browser.newContext(o);
      try {
        const page = await ctx.newPage();
        (page as PageImpl).setOwnedByNewPageClose(() => ctx.close());
        return page;
      } catch (err) {
        await ctx.close().catch(() => undefined);
        throw err;
      }
    },
    contexts: () => {
      const main = args.mainContext();
      const discovered = args.discoveredContexts ?? [];
      return [...(main ? [main] : []), ...discovered, ...args.extraContexts].filter(
        (c) => !c.isClosed()
      );
    },
    browserType: () => resolvedBrowserType,
    version: () => getCachedBrowserVersion(args.engine) || cachedVersion,
    isConnected: () => connected,
    close: async () => {
      if (closingPromise) return closingPromise;
      closingPromise = (async () => {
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
        if (args.onClose) {
          await args.onClose();
        }
        if (args.ownClient) {
          args.client.close();
        }
        emitDisconnectedOnce();
      })();
      return closingPromise;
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
      if (!connected || closingPromise) {
        throw new Error('browser.newBrowserCDPSession: Target page, context or browser has been closed');
      }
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
      if (!connected || closingPromise) {
        throw new Error('browser.startTracing: Target page, context or browser has been closed');
      }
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
      if (!connected || closingPromise) {
        throw new Error('browser.stopTracing: Target page, context or browser has been closed');
      }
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
  args.onRemoteDisconnectSetup?.(() => {
    connected = false;
    emitDisconnectedOnce();
  });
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

export function buildColdStartEnv(options: LaunchOptions, runtimeDir?: string): NodeJS.ProcessEnv {
  const childEnv: NodeJS.ProcessEnv = { ...process.env };
  delete childEnv.PLAYRIGHT_LAUNCH_OPTIONS_JSON;
  if (runtimeDir) {
    childEnv.PLAYRIGHT_RUNTIME_DIR = runtimeDir;
  }
  if (options.headless === true) {
    delete childEnv.PLAYRIGHT_HEADED;
  } else if (options.headless === false || options.devtools === true) {
    childEnv.PLAYRIGHT_HEADED = '1';
  }
  if (options.channel !== undefined) {
    childEnv.PLAYRIGHT_CHROME_CHANNEL = options.channel;
    if (options.executablePath === undefined) {
      delete childEnv.PLAYRIGHT_CHROME_PATH;
    }
  }
  if (options.executablePath !== undefined) {
    childEnv.PLAYRIGHT_CHROME_PATH = options.executablePath;
    if (options.channel === undefined) {
      delete childEnv.PLAYRIGHT_CHROME_CHANNEL;
    }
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

const RFC9110_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
const MAX_CDP_DISCOVERY_BYTES = 1024 * 1024;
const MAX_BRIDGE_HEADER_BYTES = 64 * 1024;

function stripObjectKey(obj: unknown, keyToOmit: string): Record<string, unknown> {
  const copy: Record<string, unknown> = {};
  if (!obj || typeof obj !== 'object') return copy;
  const rec = obj as Record<string, unknown>;
  const keys = new Set<string>(Object.keys(rec));
  for (const k in rec) keys.add(k);
  for (const k of keys) {
    if (k === keyToOmit) continue;
    Object.defineProperty(copy, k, {
      value: rec[k],
      enumerable: true,
      configurable: true,
      writable: true,
    });
  }
  return copy;
}

function validateOptionTimeout(timeout: unknown, methodName: string): number | undefined {
  if (timeout === undefined) return 30_000;
  if (typeof timeout !== 'number' || !Number.isFinite(timeout) || timeout < 0) {
    throw new Error(
      `PlayRight: ${methodName}() timeout must be a non-negative finite number, got ${String(timeout)}`
    );
  }
  return timeout === 0 ? undefined : Math.min(Math.ceil(timeout), MAX_TIMER_MS);
}

function validateOptionSlowMo(slowMo: unknown, methodName: string): number | undefined {
  if (slowMo === undefined) return undefined;
  if (typeof slowMo !== 'number' || !Number.isFinite(slowMo) || slowMo < 0) {
    throw new Error(
      `PlayRight: ${methodName}() slowMo must be a non-negative finite number, got ${String(slowMo)}`
    );
  }
  return slowMo;
}

/**
 * Validates HTTP headers per RFC 9110 (strict token names, Latin-1 CRLF/NUL-free values).
 */
export function validateCdpHeaders(
  headers: unknown,
  methodName = 'browserType.connectOverCDP'
): Record<string, string> {
  if (headers === undefined) return {};
  if (!headers || typeof headers !== 'object' || Array.isArray(headers)) {
    throw new Error(`PlayRight: ${methodName}() headers must be a plain string record`);
  }
  const out: Record<string, string> = {};
  for (const [name, rawVal] of Object.entries(headers as Record<string, unknown>)) {
    if (!RFC9110_TOKEN_RE.test(name)) {
      throw new Error(
        `PlayRight: ${methodName}() invalid HTTP header name ${JSON.stringify(name)}`
      );
    }
    if (typeof rawVal !== 'string') {
      throw new Error(
        `PlayRight: ${methodName}() header "${name}" value must be a string`
      );
    }
    for (let i = 0; i < rawVal.length; i++) {
      const code = rawVal.charCodeAt(i);
      const valid = code === 0x09 || (code >= 0x20 && code <= 0x7e) || (code >= 0x80 && code <= 0xff);
      if (!valid) {
        throw new Error(
          `PlayRight: ${methodName}() header "${name}" contains disallowed control or non-Latin-1 character`
        );
      }
    }
    out[name] = rawVal;
  }
  return out;
}

export function isLoopbackHost(rawHost: string): boolean {
  const trimmed = rawHost.trim().toLowerCase();
  const bare =
    trimmed.startsWith('[') && trimmed.endsWith(']') ? trimmed.slice(1, -1) : trimmed;
  if (bare === 'localhost' || bare === '::1') return true;
  if (/^127\.(?:25[0-5]|2[0-4]\d|1?\d?\d)\.(?:25[0-5]|2[0-4]\d|1?\d?\d)\.(?:25[0-5]|2[0-4]\d|1?\d?\d)$/.test(bare)) {
    return true;
  }
  return false;
}

/**
 * Validates and normalizes `launchServer({ wsPath })` (generating a 256-bit hex token by default).
 */
export function normalizeAndValidateWsPath(rawWsPath?: unknown): { wsPath: string; token: string } {
  if (rawWsPath === undefined) {
    const token = randomBytes(32).toString('hex');
    return { wsPath: `/${token}`, token };
  }
  if (typeof rawWsPath !== 'string' || rawWsPath.length === 0) {
    throw new Error('PlayRight: browserType.launchServer() wsPath must be a non-empty string');
  }
  const normalized = rawWsPath.startsWith('/') ? rawWsPath : `/${rawWsPath}`;
  const token = normalized.slice(1);
  if (token.length === 0) {
    throw new Error('PlayRight: browserType.launchServer() wsPath must include a non-empty path token');
  }
  if (
    /[\s?#\\]/.test(normalized) ||
    /[\x00-\x1f\x7f]/.test(normalized) ||
    normalized.includes('..') ||
    normalized.includes('//')
  ) {
    throw new Error(
      'PlayRight: browserType.launchServer() wsPath must not contain whitespace, query/fragment delimiters, backslashes, control characters, or ".." segments'
    );
  }
  let parsed: URL;
  try {
    parsed = new URL(`ws://127.0.0.1:1${normalized}`);
  } catch {
    throw new Error('PlayRight: browserType.launchServer() wsPath is not a valid URL path');
  }
  if (parsed.pathname !== normalized) {
    throw new Error(
      'PlayRight: browserType.launchServer() wsPath must be a normalized ASCII URL path'
    );
  }
  return { wsPath: normalized, token };
}

function extractAuthHeaderToken(headers: Record<string, string>): string {
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === 'authorization') {
      const m = /^Bearer\s+(.+)$/i.exec(v.trim());
      if (m && m[1].trim().length > 0) {
        return m[1].trim();
      }
    }
  }
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === 'x-playright-token') {
      const trimmed = v.trim();
      if (trimmed.length > 0) return trimmed;
    }
  }
  return '';
}

/**
 * Parses a `browserType.connect()` endpoint (`ws://<host>:<port>/<token>` or `tcp://<host>:<port>`)
 * without ever including bearer tokens in returned `displayUrl` or thrown error messages.
 */
export function parseConnectEndpoint(
  rawEndpoint: string,
  headers: Record<string, string> = {}
): { host: string; port: number; token: string; displayUrl: string } {
  if (typeof rawEndpoint !== 'string' || rawEndpoint.trim().length === 0) {
    throw new Error('PlayRight: browserType.connect() requires a non-empty wsEndpoint');
  }
  const trimmed = rawEndpoint.trim();
  const lower = trimmed.toLowerCase();

  if (lower.startsWith('tcp://')) {
    let parsed: { host: string; port: number; displayUrl: string };
    try {
      parsed = parseRemoteEndpoint(trimmed);
    } catch {
      throw new Error(
        'PlayRight: browserType.connect() invalid tcp:// endpoint (expected tcp://<host>:<port>)'
      );
    }
    let token = extractAuthHeaderToken(headers);
    if (!token) {
      const tokenFile = process.env.PLAYRIGHT_REMOTE_TOKEN_FILE?.trim();
      if (tokenFile) {
        token = fsSync.readFileSync(tokenFile, 'utf8').trim();
      } else if (process.env.PLAYRIGHT_REMOTE_TOKEN !== undefined) {
        token = process.env.PLAYRIGHT_REMOTE_TOKEN.trim();
      }
    }
    if (!token) {
      throw new Error(
        `PlayRight: browserType.connect(${parsed.displayUrl}) requires an authentication token ` +
          '(pass Authorization: Bearer / x-playright-token header, or set PLAYRIGHT_REMOTE_TOKEN / PLAYRIGHT_REMOTE_TOKEN_FILE)'
      );
    }
    return { ...parsed, token };
  }

  if (lower.startsWith('ws://')) {
    let url: URL;
    try {
      url = new URL(trimmed);
    } catch {
      throw new Error(
        'PlayRight: browserType.connect() received an invalid ws:// endpoint URL'
      );
    }
    if (url.username !== '' || url.password !== '') {
      throw new Error(
        'PlayRight: browserType.connect() does not allow embedded credentials in wsEndpoint'
      );
    }
    if (!url.hostname) {
      throw new Error('PlayRight: browserType.connect() wsEndpoint is missing host');
    }
    const host =
      url.hostname.startsWith('[') && url.hostname.endsWith(']')
        ? url.hostname.slice(1, -1)
        : url.hostname;
    const port = url.port ? Number.parseInt(url.port, 10) : 80;
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new Error('PlayRight: browserType.connect() wsEndpoint has an invalid port');
    }
    const displayUrl = host.includes(':') ? `ws://[${host}]:${port}` : `ws://${host}:${port}`;
    const pathToken = url.pathname.startsWith('/') ? url.pathname.slice(1) : url.pathname;
    const token = pathToken || extractAuthHeaderToken(headers);
    if (!token) {
      throw new Error(
        `PlayRight: browserType.connect(${displayUrl}) requires an authentication token in the URL path or Authorization/x-playright-token header`
      );
    }
    return { host, port, token, displayUrl };
  }

  const schemeMatch = /^([a-zA-Z][a-zA-Z0-9+.-]*:)/.exec(trimmed);
  const schemeDesc = schemeMatch ? JSON.stringify(schemeMatch[1]) : '(missing scheme)';
  throw new Error(
    `PlayRight: browserType.connect() unsupported endpoint scheme ${schemeDesc}; ` +
      'expected ws://<host>:<port>/<token> or tcp://<host>:<port>'
  );
}

function isLoopbackOrWildcardHost(rawHost: string): boolean {
  if (isLoopbackHost(rawHost)) return true;
  const trimmed = rawHost.trim().toLowerCase();
  const bare =
    trimmed.startsWith('[') && trimmed.endsWith(']') ? trimmed.slice(1, -1) : trimmed;
  return bare === '0.0.0.0' || bare === '::';
}

function defaultPortForProtocol(protocol: string): string {
  switch (protocol) {
    case 'http:':
    case 'ws:':
      return '80';
    case 'https:':
    case 'wss:':
      return '443';
    default:
      return '';
  }
}

/**
 * Resolves a `connectOverCDP()` endpoint URL (either `ws:`/`wss:` directly, or `http:`/`https:`
 * via `/json/version` discovery with a 1 MiB response cap, redirect refusal, TLS downgrade
 * protection, and strict origin/port enforcement).
 */
export async function discoverCdpWebSocketUrl(
  rawEndpoint: string,
  headers: Record<string, string>,
  deadlineAt: number | undefined
): Promise<string> {
  if (typeof rawEndpoint !== 'string' || rawEndpoint.trim().length === 0) {
    throw new Error('PlayRight: browserType.connectOverCDP() requires a non-empty endpointURL');
  }
  let url: URL;
  try {
    url = new URL(rawEndpoint.trim());
  } catch {
    throw new Error('PlayRight: browserType.connectOverCDP() received an invalid endpointURL');
  }
  if (url.username !== '' || url.password !== '') {
    throw new Error(
      'PlayRight: browserType.connectOverCDP() does not allow embedded credentials in endpointURL'
    );
  }
  if (url.protocol === 'ws:' || url.protocol === 'wss:') {
    return url.toString();
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new Error(
      `PlayRight: browserType.connectOverCDP() unsupported protocol "${url.protocol}" (expected http:, https:, ws:, or wss:)`
    );
  }

  const trimmedPath = url.pathname.replace(/\/+$/, '');
  const versionPath = trimmedPath.endsWith('/json/version')
    ? trimmedPath
    : `${trimmedPath}/json/version`;
  const discoveryUrl = `${url.origin}${versionPath}`;

  const controller = new AbortController();
  const rem = remainingLaunchTimeout(deadlineAt, 'discovering CDP /json/version', 'browserType.connectOverCDP');
  let timedOut = false;
  const timer =
    rem !== undefined
      ? setTimeout(() => {
          timedOut = true;
          controller.abort();
        }, rem)
      : undefined;

  try {
    const res = await fetch(discoveryUrl, {
      method: 'GET',
      headers,
      redirect: 'error',
      signal: controller.signal,
    });
    if (!res.ok) {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() GET ${discoveryUrl} failed with HTTP ${res.status} ${res.statusText}`
      );
    }
    const contentLengthHeader = res.headers.get('content-length');
    if (contentLengthHeader) {
      const declared = Number.parseInt(contentLengthHeader, 10);
      if (Number.isFinite(declared) && declared > MAX_CDP_DISCOVERY_BYTES) {
        throw new Error(
          `PlayRight: browserType.connectOverCDP() /json/version response exceeds ${MAX_CDP_DISCOVERY_BYTES} bytes`
        );
      }
    }
    const chunks: Uint8Array[] = [];
    let totalBytes = 0;
    if (res.body) {
      const reader = res.body.getReader();
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        if (value) {
          totalBytes += value.byteLength;
          if (totalBytes > MAX_CDP_DISCOVERY_BYTES) {
            await reader.cancel().catch(() => undefined);
            throw new Error(
              `PlayRight: browserType.connectOverCDP() /json/version response exceeds ${MAX_CDP_DISCOVERY_BYTES} bytes`
            );
          }
          chunks.push(value);
        }
      }
    }
    const bodyText = Buffer.concat(chunks.map((c) => Buffer.from(c.buffer, c.byteOffset, c.byteLength))).toString('utf8');
    let meta: { webSocketDebuggerUrl?: unknown };
    try {
      meta = JSON.parse(bodyText) as { webSocketDebuggerUrl?: unknown };
    } catch (err) {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() invalid JSON from ${discoveryUrl}: ${
          err instanceof Error ? err.message : String(err)
        }`
      );
    }
    if (typeof meta?.webSocketDebuggerUrl !== 'string' || !meta.webSocketDebuggerUrl.trim()) {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() ${discoveryUrl} did not include webSocketDebuggerUrl`
      );
    }
    let wsUrl: URL;
    try {
      wsUrl = new URL(meta.webSocketDebuggerUrl.trim());
    } catch {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() invalid webSocketDebuggerUrl returned by ${discoveryUrl}`
      );
    }
    if (wsUrl.protocol !== 'ws:' && wsUrl.protocol !== 'wss:') {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() unexpected webSocketDebuggerUrl protocol "${wsUrl.protocol}"`
      );
    }
    if (wsUrl.username !== '' || wsUrl.password !== '') {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() webSocketDebuggerUrl from ${discoveryUrl} must not contain embedded credentials`
      );
    }
    const wsIsLoopbackOrWildcard = isLoopbackOrWildcardHost(wsUrl.hostname);
    if (url.protocol === 'https:' && wsUrl.protocol === 'ws:') {
      if (wsIsLoopbackOrWildcard) {
        wsUrl.protocol = 'wss:';
      } else {
        throw new Error(
          `PlayRight: browserType.connectOverCDP() refusing insecure TLS downgrade from ${url.protocol} discovery to ${wsUrl.protocol} webSocketDebuggerUrl`
        );
      }
    }
    if (wsIsLoopbackOrWildcard) {
      wsUrl.hostname = url.hostname;
      wsUrl.port = url.port;
    }
    const expectedPort = url.port || defaultPortForProtocol(url.protocol);
    const actualPort = wsUrl.port || defaultPortForProtocol(wsUrl.protocol);
    if (wsUrl.hostname !== url.hostname || actualPort !== expectedPort) {
      throw new Error(
        `PlayRight: browserType.connectOverCDP() webSocketDebuggerUrl origin (${wsUrl.hostname}:${actualPort}) does not match discovery endpoint (${url.hostname}:${expectedPort})`
      );
    }
    return wsUrl.toString();
  } catch (err) {
    if (timedOut) {
      throw new TimeoutError(
        `browserType.connectOverCDP() timed out while fetching ${discoveryUrl}`
      );
    }
    throw err;
  } finally {
    if (timer) clearTimeout(timer);
  }
}

async function createWssToWsBridge(
  targetWssUrl: URL,
  deadlineAt: number | undefined
): Promise<{ localWsUrl: string; close: () => Promise<void> }> {
  if (targetWssUrl.username !== '' || targetWssUrl.password !== '') {
    throw new Error(
      'PlayRight: browserType.connectOverCDP() does not allow embedded credentials in wss:// URL'
    );
  }
  const secretPath = `/${randomBytes(24).toString('hex')}`;
  const expectedPathBuf = Buffer.from(secretPath, 'utf8');
  const targetHost =
    targetWssUrl.hostname.startsWith('[') && targetWssUrl.hostname.endsWith(']')
      ? targetWssUrl.hostname.slice(1, -1)
      : targetWssUrl.hostname;
  const targetPort = targetWssUrl.port ? Number.parseInt(targetWssUrl.port, 10) : 443;
  const activeSockets = new Set<net.Socket>();
  let closed = false;

  const server = net.createServer((localSock) => {
    if (closed) {
      localSock.destroy();
      return;
    }
    activeSockets.add(localSock);
    localSock.setNoDelay(true);

    const chunks: Buffer[] = [];
    let totalLen = 0;
    let upgraded = false;
    const headerTimer = setTimeout(() => {
      if (!upgraded) localSock.destroy();
    }, 10_000);
    localSock.on('close', () => {
      clearTimeout(headerTimer);
      activeSockets.delete(localSock);
    });

    const onData = (chunk: Buffer) => {
      if (upgraded) return;
      totalLen += chunk.length;
      if (totalLen > MAX_BRIDGE_HEADER_BYTES) {
        clearTimeout(headerTimer);
        localSock.destroy();
        return;
      }
      chunks.push(chunk);
      const combined = Buffer.concat(chunks, totalLen);
      const headerEnd = combined.indexOf('\r\n\r\n');
      if (headerEnd < 0) return;

      upgraded = true;
      clearTimeout(headerTimer);
      localSock.off('data', onData);
      localSock.pause();

      const headerText = combined.subarray(0, headerEnd).toString('latin1');
      const remainder = combined.subarray(headerEnd + 4);
      const lines = headerText.split('\r\n');
      for (const line of lines) {
        if (line.includes('\r') || line.includes('\n')) {
          localSock.destroy();
          return;
        }
      }
      const reqLine = lines[0] ?? '';
      const match = /^GET (\S+) HTTP\/1\.1$/.exec(reqLine);
      if (!match) {
        localSock.destroy();
        return;
      }
      const reqPathBuf = Buffer.from(match[1], 'utf8');
      if (
        reqPathBuf.length !== expectedPathBuf.length ||
        !timingSafeEqual(reqPathBuf, expectedPathBuf)
      ) {
        localSock.destroy();
        return;
      }

      const targetPath = `${targetWssUrl.pathname || '/'}${targetWssUrl.search}`;
      const rewrittenLines = [`GET ${targetPath} HTTP/1.1`];
      let sawHost = false;
      for (let i = 1; i < lines.length; i++) {
        const line = lines[i];
        if (/^host\s*:/i.test(line)) {
          rewrittenLines.push(`Host: ${targetWssUrl.host}`);
          sawHost = true;
        } else {
          rewrittenLines.push(line);
        }
      }
      if (!sawHost) {
        rewrittenLines.push(`Host: ${targetWssUrl.host}`);
      }
      const upstreamReq = Buffer.from(`${rewrittenLines.join('\r\n')}\r\n\r\n`, 'latin1');

      const tlsSock = tls.connect({
        host: targetHost,
        port: targetPort,
        servername: net.isIP(targetHost) ? undefined : targetHost,
        rejectUnauthorized: true,
      });
      activeSockets.add(tlsSock);
      tlsSock.setNoDelay(true);
      tlsSock.on('close', () => {
        activeSockets.delete(tlsSock);
        if (!localSock.destroyed) localSock.destroy();
      });
      tlsSock.on('error', () => {
        if (!localSock.destroyed) localSock.destroy();
      });
      localSock.on('error', () => {
        if (!tlsSock.destroyed) tlsSock.destroy();
      });
      localSock.on('close', () => {
        if (!tlsSock.destroyed) tlsSock.destroy();
      });

      tlsSock.once('secureConnect', () => {
        if (closed || localSock.destroyed) {
          tlsSock.destroy();
          return;
        }
        tlsSock.write(upstreamReq);
        if (remainder.length > 0) {
          tlsSock.write(remainder);
        }
        localSock.resume();
        localSock.pipe(tlsSock);
        tlsSock.pipe(localSock);
      });
    };

    localSock.on('data', onData);
  });

  await raceLaunchDeadline(
    new Promise<void>((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', () => {
        server.off('error', reject);
        resolve();
      });
    }),
    deadlineAt,
    'starting local wss:// CDP bridge',
    'browserType.connectOverCDP'
  );

  const addr = server.address();
  if (!addr || typeof addr === 'string') {
    server.close();
    throw new Error('PlayRight: failed to bind local wss:// CDP bridge');
  }
  const localWsUrl = `ws://127.0.0.1:${addr.port}${secretPath}`;
  return {
    localWsUrl,
    close: async () => {
      if (closed) return;
      closed = true;
      for (const s of activeSockets) {
        s.destroy();
      }
      activeSockets.clear();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

interface PrivateDaemonHandle {
  child: ChildProcess;
  runtimeDir: string;
  socketPath: string;
  endpointKey: string;
  stopGraceful: (graceMs?: number) => Promise<void>;
  killHard: () => Promise<void>;
  onExit: (cb: () => void) => void;
}

function killProcessGroup(child: ChildProcess, signal: NodeJS.Signals): void {
  const pid = child.pid;
  if (typeof pid === 'number' && pid > 0) {
    try {
      process.kill(-pid, signal);
      return;
    } catch {
      // Fall back to direct child kill when process group is already gone or unsupported.
    }
  }
  try {
    child.kill(signal);
  } catch {
    // Already exited
  }
}

async function createPrivateRuntimeDir(): Promise<string> {
  const baseTmp = os.tmpdir();
  let dir = await fs.mkdtemp(path.join(baseTmp, 'pr-'));
  // macOS sun_path limit is 104 bytes; fall back to /tmp if os.tmpdir() is unusually long.
  if (
    process.platform !== 'win32' &&
    Buffer.byteLength(path.join(dir, 'playrightd.sock'), 'utf8') > 100
  ) {
    await fs.rm(dir, { recursive: true, force: true }).catch(() => undefined);
    dir = await fs.mkdtemp('/tmp/pr-');
  }
  await fs.chmod(dir, 0o700).catch(() => undefined);
  return dir;
}

async function spawnPrivateDaemon(opts: {
  env: Record<string, string | undefined>;
  deadlineAt: number | undefined;
  phase: string;
  methodName: string;
  waitForRemoteAddr?: boolean;
  daemonToken?: string;
}): Promise<PrivateDaemonHandle> {
  // @ts-expect-error -- JS helper shipped under ../bin/resolveBinary.mjs
  const { resolveBinaryPath } = (await import('../bin/resolveBinary.mjs')) as {
    resolveBinaryPath(): Promise<string>;
  };
  const binPath = await raceLaunchDeadline(
    resolveBinaryPath(),
    opts.deadlineAt,
    'resolving playright binary',
    opts.methodName
  );
  const runtimeDir = await createPrivateRuntimeDir();
  const socketPath = path.join(runtimeDir, 'playrightd.sock');
  const remoteAddrPath = path.join(runtimeDir, 'remote.addr');

  const childEnv: NodeJS.ProcessEnv = { ...process.env };
  for (const key of [
    'PLAYRIGHT_REMOTE',
    'PLAYRIGHT_REMOTE_TOKEN',
    'PLAYRIGHT_REMOTE_TOKEN_FILE',
    'PLAYRIGHT_SOCKET',
    'PLAYRIGHT_LAUNCH_OPTIONS_JSON',
    'PLAYRIGHT_PERSISTENT_USER_DATA_DIR',
    'PLAYRIGHT_CDP_ENDPOINT',
    'PLAYRIGHT_CDP_HEADERS_JSON',
    'PLAYRIGHT_DAEMON_LISTEN',
    'PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND',
    'PLAYRIGHT_DAEMON_TOKEN',
    'PLAYRIGHT_DAEMON_TOKEN_FILE',
    'PLAYRIGHT_TCP_READONLY_LIFECYCLE',
    'PLAYRIGHT_SERVER_ENGINE',
  ]) {
    delete childEnv[key];
  }
  childEnv.PLAYRIGHT_RUNTIME_DIR = runtimeDir;
  for (const [k, v] of Object.entries(opts.env)) {
    if (v === undefined) delete childEnv[k];
    else childEnv[k] = v;
  }

  let child: ChildProcess;
  try {
    if (opts.daemonToken !== undefined) {
      const tokenFilePath = path.join(runtimeDir, 'server.token');
      await fs.writeFile(tokenFilePath, opts.daemonToken, { encoding: 'utf8', mode: 0o600 });
      await fs.chmod(tokenFilePath, 0o600).catch(() => undefined);
      childEnv.PLAYRIGHT_DAEMON_TOKEN_FILE = tokenFilePath;
    }
    child = spawn(binPath, ['daemon', 'run', '--detached'], {
      detached: true,
      stdio: ['ignore', 'ignore', 'pipe'],
      env: childEnv,
    });
  } catch (err) {
    await fs.rm(runtimeDir, { recursive: true, force: true }).catch(() => undefined);
    throw err;
  }

  let stderr = '';
  child.stderr?.setEncoding('utf8');
  child.stderr?.on('data', (chunk: string) => {
    if (stderr.length < 4096) stderr += chunk;
  });

  let exited = false;
  let exitInfo = '';
  const exitCallbacks = new Set<() => void>();
  let resolveExit!: () => void;
  const exitPromise = new Promise<void>((resolve) => {
    resolveExit = resolve;
  });

  const markExited = (info: string) => {
    if (exited) return;
    exited = true;
    exitInfo = info;
    process.off('exit', onProcessExit);
    resolveExit();
    for (const cb of [...exitCallbacks]) {
      try {
        cb();
      } catch {
        // Ignore callback error
      }
    }
    exitCallbacks.clear();
  };

  const onProcessExit = () => {
    if (!exited) {
      killProcessGroup(child, 'SIGKILL');
    }
    try {
      fsSync.rmSync(runtimeDir, { recursive: true, force: true });
    } catch {
      // Best-effort temp dir cleanup on process exit
    }
  };
  process.once('exit', onProcessExit);

  child.once('error', (err) => {
    markExited(`spawn error: ${err.message}`);
  });
  child.once('exit', (code, signal) => {
    markExited(
      signal !== null ? `exited via signal ${signal}` : `exited with code ${code ?? 'unknown'}`
    );
  });

  const pollReady = async (): Promise<void> => {
    while (true) {
      if (exited) {
        const detail = stderr.trim();
        throw new Error(
          `Private playrightd ${exitInfo} while ${opts.phase}${detail ? `: ${detail}` : ''}`
        );
      }
      remainingLaunchTimeout(opts.deadlineAt, opts.phase, opts.methodName);
      let sockReady = false;
      try {
        const st = fsSync.lstatSync(socketPath);
        if (!st.isSymbolicLink() && st.isSocket()) {
          sockReady = true;
        }
      } catch {
        // Not created yet
      }
      let addrReady = !opts.waitForRemoteAddr;
      if (sockReady && opts.waitForRemoteAddr) {
        try {
          const content = fsSync.readFileSync(remoteAddrPath, 'utf8').trim();
          if (content.length > 0) addrReady = true;
        } catch {
          // Not written yet
        }
      }
      if (sockReady && addrReady) {
        verifyLocalSocketOwnership(socketPath, { requireExists: true });
        return;
      }
      await new Promise<void>((resolve) => setTimeout(resolve, 15));
    }
  };

  try {
    await raceLaunchDeadline(pollReady(), opts.deadlineAt, opts.phase, opts.methodName);
  } catch (err) {
    killProcessGroup(child, 'SIGKILL');
    child.stderr?.destroy();
    await Promise.race([exitPromise, new Promise<void>((r) => setTimeout(r, 1000))]);
    process.off('exit', onProcessExit);
    await fs.rm(runtimeDir, { recursive: true, force: true }).catch(() => undefined);
    throw err;
  }

  const endpointKey = registerDaemonEndpoint({ kind: 'uds', path: socketPath });
  let stopPromise: Promise<void> | null = null;
  let killPromise: Promise<void> | null = null;

  const finalizeCleanup = async () => {
    process.off('exit', onProcessExit);
    child.stderr?.destroy();
    unregisterDaemonEndpoint(endpointKey);
    await fs.rm(runtimeDir, { recursive: true, force: true }).catch(() => undefined);
  };

  const stopGraceful = async (graceMs = 5_000): Promise<void> => {
    if (stopPromise) return stopPromise;
    stopPromise = (async () => {
      if (!exited) {
        const shutdownClient = new DaemonSocketClient(endpointKey);
        try {
          await shutdownClient
            .send('default', 'shutdown', undefined, {
              privileged: true,
              timeoutMs: Math.min(graceMs, 3_000),
            })
            .catch(() => undefined);
        } finally {
          shutdownClient.close();
        }
        await Promise.race([exitPromise, new Promise<void>((r) => setTimeout(r, graceMs))]);
      }
      if (!exited) {
        killProcessGroup(child, 'SIGTERM');
        await Promise.race([exitPromise, new Promise<void>((r) => setTimeout(r, 1_000))]);
      }
      if (!exited) {
        killProcessGroup(child, 'SIGKILL');
        await Promise.race([exitPromise, new Promise<void>((r) => setTimeout(r, 500))]);
      }
      await finalizeCleanup();
    })();
    return stopPromise;
  };

  const killHard = async (): Promise<void> => {
    if (killPromise) return killPromise;
    killPromise = (async () => {
      if (!exited) {
        killProcessGroup(child, 'SIGKILL');
        await Promise.race([exitPromise, new Promise<void>((r) => setTimeout(r, 2_000))]);
      }
      await finalizeCleanup();
    })();
    return killPromise;
  };

  return {
    child,
    runtimeDir,
    socketPath,
    endpointKey,
    stopGraceful,
    killHard,
    onExit: (cb: () => void) => {
      if (exited) {
        queueMicrotask(cb);
      } else {
        exitCallbacks.add(cb);
      }
    },
  };
}

export function buildLaunchOptionsEnvOverrides(
  options: LaunchOptions
): Record<string, string | undefined> {
  const overrides: Record<string, string | undefined> = {};
  if (options.headless === true) {
    overrides.PLAYRIGHT_HEADED = undefined;
  } else if (options.headless === false || options.devtools === true) {
    overrides.PLAYRIGHT_HEADED = '1';
  }
  if (options.channel !== undefined) {
    overrides.PLAYRIGHT_CHROME_CHANNEL = options.channel;
    if (options.executablePath === undefined) {
      overrides.PLAYRIGHT_CHROME_PATH = undefined;
    }
  }
  if (options.executablePath !== undefined) {
    overrides.PLAYRIGHT_CHROME_PATH = options.executablePath;
    if (options.channel === undefined) {
      overrides.PLAYRIGHT_CHROME_CHANNEL = undefined;
    }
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
  if (options.proxy !== undefined) {
    const proxyPayload: Record<string, unknown> = {
      server: options.proxy.server,
    };
    if (options.proxy.bypass !== undefined) {
      proxyPayload.bypass = options.proxy.bypass;
    }
    launchPayload.proxy = proxyPayload;
  }
  if (Object.keys(launchPayload).length > 0) {
    overrides.PLAYRIGHT_LAUNCH_OPTIONS_JSON = JSON.stringify(launchPayload);
  }
  return overrides;
}

function parseBoundRemoteAddr(raw: string): { host: string; port: number; displayHost: string } {
  const trimmed = raw.trim();
  let host: string;
  let portStr: string;
  if (trimmed.startsWith('[')) {
    const idx = trimmed.indexOf(']:');
    if (idx < 0) {
      throw new Error(`PlayRight: malformed remote.addr "${trimmed}"`);
    }
    host = trimmed.slice(1, idx);
    portStr = trimmed.slice(idx + 2);
  } else {
    const idx = trimmed.lastIndexOf(':');
    if (idx <= 0) {
      throw new Error(`PlayRight: malformed remote.addr "${trimmed}"`);
    }
    host = trimmed.slice(0, idx);
    portStr = trimmed.slice(idx + 1);
  }
  const port = Number.parseInt(portStr, 10);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`PlayRight: invalid port in remote.addr "${trimmed}"`);
  }
  const displayHost = host.includes(':') ? `[${host}]` : host;
  return { host, port, displayHost };
}

function remainingLaunchTimeout(
  deadlineAt: number | undefined,
  phase: string,
  methodName = 'browserType.launch'
): number | undefined {
  if (deadlineAt === undefined) return undefined;
  const rem = deadlineAt - Date.now();
  if (rem <= 0) {
    throw new TimeoutError(`${methodName}() timed out while ${phase}`);
  }
  return Math.min(rem, MAX_TIMER_MS);
}

async function raceLaunchDeadline<T>(
  promise: Promise<T>,
  deadlineAt: number | undefined,
  phase: string,
  methodName = 'browserType.launch'
): Promise<T> {
  const boundedMs = remainingLaunchTimeout(deadlineAt, phase, methodName);
  if (boundedMs === undefined) return await promise;
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => {
          reject(new TimeoutError(`${methodName}() timed out after ${boundedMs}ms while ${phase}`));
        }, boundedMs);
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

async function spawnDaemonStart(
  options: LaunchOptions,
  runtimeDir: string | undefined,
  deadlineAt: number | undefined
): Promise<void> {
  // @ts-expect-error -- JS helper shipped under ../bin/resolveBinary.mjs
  const { resolveBinaryPath } = (await import('../bin/resolveBinary.mjs')) as {
    resolveBinaryPath(): Promise<string>;
  };
  const binPath = await raceLaunchDeadline(resolveBinaryPath(), deadlineAt, 'resolving playright binary');
  const childEnv = buildColdStartEnv(options, runtimeDir);

  await new Promise<void>((resolve, reject) => {
    let boundedMs: number | undefined;
    try {
      boundedMs = remainingLaunchTimeout(deadlineAt, 'starting playrightd');
    } catch (err) {
      reject(err);
      return;
    }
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
            reject(new TimeoutError(`playright daemon start timed out after ${boundedMs}ms`));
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

  const deadlineAt = timeoutMs !== undefined ? Date.now() + timeoutMs : undefined;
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
      statusResp = await client.send('default', 'status', undefined, {
        timeoutMs: remainingLaunchTimeout(deadlineAt, 'checking daemon status'),
      });
    } catch (err) {
      client.close();
      throw err;
    }
  } else {
    try {
      statusResp = await client.send('default', 'status', undefined, {
        timeoutMs: remainingLaunchTimeout(deadlineAt, 'checking daemon status'),
      });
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
      await spawnDaemonStart(options, activeSocket ? path.dirname(activeSocket) : runtimeDir, deadlineAt);
      verifyLocalSocketOwnership(socketPath, { requireExists: true });
      const freshClient = new DaemonSocketClient(socketPath);
      return await finishStandaloneLaunch(engine, browserType, freshClient, socketPath, options, deadlineAt, undefined);
    }
  }

  const launchInfo = (
    statusResp.data?.payload as { launch_info?: Record<string, unknown> } | undefined
  )?.launch_info;
  warnWarmDaemonLaunchMismatch(options, launchInfo);
  return await finishStandaloneLaunch(engine, browserType, client, socketPath, options, deadlineAt, launchInfo);
}

async function finishStandaloneLaunch(
  engine: 'chromium' | 'webkit',
  browserType: BrowserType,
  client: DaemonSocketClient,
  socketPath: string,
  options: LaunchOptions,
  deadlineAt: number | undefined,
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
      { privileged: true, timeoutMs: remainingLaunchTimeout(deadlineAt, 'warming up browser engine') }
    );
    const leased = leaseResp.data?.payload as
      | { session_id?: string; browser_version?: string | null }
      | undefined;
    if (leased?.browser_version) {
      initialVersion = leased.browser_version;
      setCachedBrowserVersion(engine, leased.browser_version);
    }
    if (leased?.session_id) {
      const releaseTimeout =
        deadlineAt !== undefined ? Math.max(1_000, Math.min(deadlineAt - Date.now(), MAX_TIMER_MS)) : undefined;
      await client
        .send(leased.session_id, 'release_test_context', {}, { privileged: true, timeoutMs: releaseTimeout })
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

async function launchPersistentBrowserContext(
  engine: EngineName | 'firefox',
  browserType: BrowserType,
  userDataDir: string,
  options: LaunchPersistentContextOptions = {}
): Promise<BrowserContext> {
  if (engine === 'firefox') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        'UnsupportedByEngine: firefox.launchPersistentContext() is not supported by PlayRight yet (see issue #86). Use chromium.launchPersistentContext().',
      retryable: false,
    });
  }
  if (engine !== 'chromium') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        `UnsupportedByEngine: ${engine}.launchPersistentContext() is not supported ` +
        '(macOS WKWebsiteDataStore cannot bind an arbitrary filesystem userDataDir). Use chromium.launchPersistentContext().',
      retryable: false,
    });
  }
  if (typeof userDataDir !== 'string') {
    throw new Error('PlayRight: browserType.launchPersistentContext() userDataDir must be a string');
  }
  assertSupportedOptions('browserType.launchPersistentContext', options);
  const timeoutMs = validateOptionTimeout(options.timeout, 'browserType.launchPersistentContext');
  const slowMo = validateOptionSlowMo(options.slowMo, 'browserType.launchPersistentContext');
  if (
    options.executablePath !== undefined &&
    (typeof options.executablePath !== 'string' || !fsSync.existsSync(options.executablePath))
  ) {
    throw new Error(
      `PlayRight: browserType.launchPersistentContext() executablePath does not exist: ${String(options.executablePath)}`
    );
  }

  const deadlineAt = timeoutMs !== undefined ? Date.now() + timeoutMs : undefined;
  let resolvedUserDataDir: string;
  let ephemeralUserDataDir = false;
  let onProfileExit: (() => void) | null = null;
  const cleanupEphemeralProfile = async (): Promise<void> => {
    if (!ephemeralUserDataDir) return;
    if (onProfileExit) {
      process.off('exit', onProfileExit);
      onProfileExit = null;
    }
    await fs.rm(resolvedUserDataDir, { recursive: true, force: true }).catch(() => undefined);
  };
  if (userDataDir === '') {
    resolvedUserDataDir = await fs.mkdtemp(path.join(os.tmpdir(), 'playright-profile-'));
    await fs.chmod(resolvedUserDataDir, 0o700).catch(() => undefined);
    ephemeralUserDataDir = true;
    onProfileExit = () => {
      try {
        fsSync.rmSync(resolvedUserDataDir, { recursive: true, force: true });
      } catch {
        // Best-effort temp profile dir cleanup on process exit
      }
    };
    process.once('exit', onProfileExit);
  } else {
    resolvedUserDataDir = path.resolve(userDataDir);
    await fs.mkdir(resolvedUserDataDir, { recursive: true, mode: 0o700 });
  }

  const daemonEnv: Record<string, string | undefined> = {
    ...buildLaunchOptionsEnvOverrides(options),
    PLAYRIGHT_PERSISTENT_USER_DATA_DIR: resolvedUserDataDir,
    PLAYRIGHT_SERVER_ENGINE: 'chromium',
  };

  let daemon: PrivateDaemonHandle;
  try {
    daemon = await spawnPrivateDaemon({
      env: daemonEnv,
      deadlineAt,
      phase: 'starting persistent playrightd',
      methodName: 'browserType.launchPersistentContext',
    });
  } catch (err) {
    await cleanupEphemeralProfile();
    throw err;
  }

  const baseUseOpts: PlayRightUseOptions = {
    viewport: options.viewport,
    deviceScaleFactor: options.deviceScaleFactor,
    colorScheme: options.colorScheme,
    reducedMotion: options.reducedMotion,
    forcedColors: options.forcedColors,
    contrast: options.contrast,
    locale: options.locale,
    timezoneId: options.timezoneId,
    offline: options.offline,
    geolocation: options.geolocation,
    userAgent: options.userAgent,
    isMobile: options.isMobile,
    hasTouch: options.hasTouch,
    httpCredentials: options.httpCredentials,
    javaScriptEnabled: options.javaScriptEnabled,
    permissions: options.permissions,
    acceptDownloads: options.acceptDownloads,
    extraHTTPHeaders: options.extraHTTPHeaders,
    ignoreHTTPSErrors: options.ignoreHTTPSErrors,
    baseURL: options.baseURL,
    recordHar: options.recordHar,
    actionTimeout: options.actionTimeout,
    navigationTimeout: options.navigationTimeout,
    proxy: options.proxy,
    ...(slowMo !== undefined ? { launchOptions: { slowMo } } : {}),
  };

  const client = new DaemonSocketClient(daemon.endpointKey);
  let leased: { sessionId: string; page: PageImpl; context: BrowserContextImpl };
  try {
    leased = await leaseBrowserContext(
      client,
      daemon.endpointKey,
      'chromium',
      baseUseOpts,
      process.cwd(),
      options.recordVideo,
      {
        useDefaultContext: true,
        noViewport: options.viewport === null,
        timeoutMs: remainingLaunchTimeout(
          deadlineAt,
          'leasing persistent context',
          'browserType.launchPersistentContext'
        ),
      }
    );
  } catch (err) {
    client.close();
    await daemon.stopGraceful(3_000).catch(() => undefined);
    await cleanupEphemeralProfile();
    throw err;
  }

  let triggerBrowserDisconnect: (() => void) | null = null;
  let shutdownPromise: Promise<void> | null = null;
  const shutdownPersistent = async (): Promise<void> => {
    if (shutdownPromise) return shutdownPromise;
    shutdownPromise = (async () => {
      try {
        await client
          .send(leased.sessionId, 'release_test_context', {}, { privileged: true, timeoutMs: 2_000 })
          .catch(() => undefined);
      } finally {
        client.close();
      }
      await daemon.stopGraceful(5_000).catch(() => undefined);
      await cleanupEphemeralProfile();
      triggerBrowserDisconnect?.();
    })();
    return shutdownPromise;
  };

  const browser = makeBrowser({
    client,
    socketPath: daemon.endpointKey,
    engine: 'chromium',
    configDir: process.cwd(),
    baseUse: () => ({
      ...(options.proxy ? { proxy: options.proxy } : {}),
      ...(slowMo !== undefined ? { launchOptions: { slowMo } } : {}),
    }),
    mainContext: () => leased.context,
    extraContexts: [],
    browserCdpSessions: [],
    browserTracingState: { active: false },
    ownClient: false,
    browserType,
    onClose: async () => {
      if (!leased.context.isClosed()) {
        await leased.context.close().catch(() => undefined);
      }
      await shutdownPersistent();
    },
    onRemoteDisconnectSetup: (trigger) => {
      triggerBrowserDisconnect = trigger;
      client.setOnDisconnect(() => trigger());
      daemon.onExit(() => trigger());
    },
  });

  leased.context.setBrowser(browser);
  leased.context.onClose(async () => {
    await shutdownPersistent();
  });

  return leased.context;
}

async function connectBrowserOverCDP(
  engine: EngineName | 'firefox',
  browserType: BrowserType,
  endpointURLOrOpts: string | (ConnectOverCDPOptions & { wsEndpoint?: string }),
  options?: ConnectOverCDPOptions
): Promise<Browser> {
  if (engine !== 'chromium') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message: `UnsupportedByEngine: ${engine}.connectOverCDP() is only supported for chromium.`,
      retryable: false,
    });
  }

  let rawEndpoint: unknown;
  let opts: ConnectOverCDPOptions;
  if (typeof endpointURLOrOpts === 'string') {
    rawEndpoint = endpointURLOrOpts;
    opts = options ?? {};
    assertSupportedOptions('browserType.connectOverCDP', opts);
  } else if (endpointURLOrOpts && typeof endpointURLOrOpts === 'object') {
    const rec = endpointURLOrOpts as Record<string, unknown>;
    assertSupportedOptions('browserType.connectOverCDP', stripObjectKey(rec, 'wsEndpoint'));
    rawEndpoint = rec.endpointURL ?? rec.wsEndpoint;
    opts = endpointURLOrOpts;
  } else {
    throw new Error(
      'PlayRight: browserType.connectOverCDP() expected an endpointURL string or options object'
    );
  }

  if (typeof rawEndpoint !== 'string' || rawEndpoint.trim().length === 0) {
    throw new Error('PlayRight: browserType.connectOverCDP() requires a non-empty endpointURL');
  }
  const timeoutMs = validateOptionTimeout(opts.timeout, 'browserType.connectOverCDP');
  const slowMo = validateOptionSlowMo(opts.slowMo, 'browserType.connectOverCDP');
  const validatedHeaders = validateCdpHeaders(opts.headers, 'browserType.connectOverCDP');
  const deadlineAt = timeoutMs !== undefined ? Date.now() + timeoutMs : undefined;

  const resolvedWsUrl = await discoverCdpWebSocketUrl(rawEndpoint, validatedHeaders, deadlineAt);
  const parsedWs = new URL(resolvedWsUrl);

  let wssBridge: { localWsUrl: string; close: () => Promise<void> } | null = null;
  let daemonWsUrl = resolvedWsUrl;
  if (parsedWs.protocol === 'wss:') {
    wssBridge = await createWssToWsBridge(parsedWs, deadlineAt);
    daemonWsUrl = wssBridge.localWsUrl;
  }

  const daemonEnv: Record<string, string | undefined> = {
    PLAYRIGHT_CDP_ENDPOINT: daemonWsUrl,
    PLAYRIGHT_SERVER_ENGINE: 'chromium',
    ...(Object.keys(validatedHeaders).length > 0
      ? { PLAYRIGHT_CDP_HEADERS_JSON: JSON.stringify(validatedHeaders) }
      : {}),
  };

  let daemon: PrivateDaemonHandle;
  try {
    daemon = await spawnPrivateDaemon({
      env: daemonEnv,
      deadlineAt,
      phase: 'starting CDP bridge playrightd',
      methodName: 'browserType.connectOverCDP',
    });
  } catch (err) {
    if (wssBridge) await wssBridge.close().catch(() => undefined);
    throw err;
  }

  const client = new DaemonSocketClient(daemon.endpointKey);
  let discoverResp;
  try {
    discoverResp = await client.send('default', 'discover_cdp_contexts', undefined, {
      privileged: true,
      timeoutMs: remainingLaunchTimeout(
        deadlineAt,
        'discovering CDP contexts',
        'browserType.connectOverCDP'
      ),
    });
  } catch (err) {
    client.close();
    await daemon.stopGraceful(3_000).catch(() => undefined);
    if (wssBridge) await wssBridge.close().catch(() => undefined);
    throw err;
  }

  const payload = (discoverResp.data?.payload ?? {}) as {
    browser_version?: string | null;
    contexts?: Array<{
      browser_context_id?: string;
      is_default?: boolean;
      pages?: Array<{
        session_id: string;
        url?: string;
        viewport?: unknown;
      }>;
    }>;
  };
  const initialVersion =
    typeof payload.browser_version === 'string' ? payload.browser_version : '';
  if (initialVersion) {
    setCachedBrowserVersion('chromium', initialVersion);
  }

  const baseUseOpts: PlayRightUseOptions = {
    ...(slowMo !== undefined ? { launchOptions: { slowMo } } : {}),
  };
  const configDir = process.cwd();
  const discoveredContexts: BrowserContextImpl[] = [];
  const contextClients: DaemonSocketClient[] = [];
  const rawContexts =
    Array.isArray(payload.contexts) && payload.contexts.length > 0
      ? payload.contexts
      : [{ browser_context_id: '', is_default: true, pages: [] }];

  try {
    for (const ctxInfo of rawContexts) {
      const rawPages = Array.isArray(ctxInfo.pages) ? ctxInfo.pages : [];
      const contextClient = new DaemonSocketClient(daemon.endpointKey);
      contextClients.push(contextClient);
      const isDefault = ctxInfo.is_default !== false;
      const createFreshPage = async (): Promise<PageImpl> => {
        const leaseResp = await client.send(
          'default',
          'lease_test_context',
          {
            engine: 'chromium',
            use_default_context: isDefault,
            no_viewport: true,
          },
          { privileged: true }
        );
        const leased = leaseResp.data?.payload as {
          session_id?: string;
          viewport?: unknown;
        };
        if (!leased?.session_id) {
          throw new Error('connectOverCDP: failed to create page in empty context');
        }
        return new PageImpl(contextClient, daemon.endpointKey, leased.session_id, {
          ownsClient: false,
          isPrimary: true,
          closeSessionOnClose: true,
          viewport: viewportOf(leased.viewport),
          slowMo,
        });
      };

      let ctxImpl: BrowserContextImpl;
      if (rawPages.length > 0) {
        const builtPages = rawPages.map((p, idx) => {
          const page = new PageImpl(contextClient, daemon.endpointKey, p.session_id, {
            ownsClient: false,
            isPrimary: idx === 0,
            closeSessionOnClose: true,
            viewport: viewportOf(p.viewport),
            slowMo,
          });
          if (typeof p.url === 'string' && p.url.length > 0) {
            page.setKnownUrl(p.url);
          }
          return page;
        });
        ctxImpl = new BrowserContextImpl(builtPages[0]);
        ctxImpl.setEmptyContextPageFactory(createFreshPage);
        ctxImpl.engineName = 'chromium';
        if (builtPages.length > 1) {
          ctxImpl.attachDiscoveredPages(builtPages.slice(1));
        }
      } else {
        ctxImpl = BrowserContextImpl.createEmpty({
          socketPath: daemon.endpointKey,
          onFirstNewPage: createFreshPage,
        });
        ctxImpl.engineName = 'chromium';
      }
      ctxImpl.onClose(async () => {
        const idx = discoveredContexts.indexOf(ctxImpl);
        if (idx >= 0) discoveredContexts.splice(idx, 1);
        contextClient.close();
      });
      const reqInit = await buildRequestContextInit(
        {},
        baseUseOpts,
        configDir,
        contextCookieStore(ctxImpl)
      );
      ctxImpl.request = new APIRequestContextImpl(reqInit);
      discoveredContexts.push(ctxImpl);
    }
  } catch (err) {
    for (const ctx of discoveredContexts) {
      await ctx.cleanupLocal().catch(() => undefined);
    }
    for (const ctxClient of contextClients) {
      ctxClient.close();
    }
    client.close();
    await daemon.stopGraceful(3_000).catch(() => undefined);
    if (wssBridge) await wssBridge.close().catch(() => undefined);
    throw err;
  }

  const browser = makeBrowser({
    client,
    socketPath: daemon.endpointKey,
    engine: 'chromium',
    configDir,
    baseUse: () => baseUseOpts,
    mainContext: () => null,
    discoveredContexts,
    extraContexts: [],
    browserCdpSessions: [],
    browserTracingState: { active: false },
    ownClient: false,
    browserType,
    initialVersion,
    onClose: async () => {
      // Stop the private daemon first so it detaches CDP cleanly without closing external tabs.
      await daemon.stopGraceful(3_000).catch(() => undefined);
      for (const ctx of discoveredContexts) {
        await ctx.cleanupLocal().catch(() => undefined);
      }
      for (const ctxClient of contextClients) {
        ctxClient.close();
      }
      if (wssBridge) {
        await wssBridge.close().catch(() => undefined);
      }
      client.close();
    },
    onRemoteDisconnectSetup: (trigger) => {
      client.setOnDisconnect(() => trigger());
      daemon.onExit(() => trigger());
    },
  });

  for (const ctx of discoveredContexts) {
    ctx.setBrowser(browser);
  }
  return browser;
}

async function launchBrowserServer(
  engine: EngineName | 'firefox',
  options: LaunchServerOptions = {}
): Promise<BrowserServer & AsyncDisposableCompat> {
  if (engine === 'firefox') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        'UnsupportedByEngine: firefox.launchServer() is not supported by PlayRight yet (see issue #86). Use chromium.launchServer() or webkit.launchServer().',
      retryable: false,
    });
  }
  if (engine !== 'chromium' && engine !== 'webkit') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message: `UnsupportedByEngine: ${engine}.launchServer() is not supported.`,
      retryable: false,
    });
  }
  assertSupportedOptions('browserType.launchServer', options);
  if (engine === 'webkit') {
    for (const key of WEBKIT_UNSUPPORTED_LAUNCH_OPTS) {
      if ((options as Record<string, unknown>)[key] !== undefined) {
        throw new PlayRightRpcError({
          code: 'UnsupportedByEngine',
          message: `UnsupportedByEngine: webkit.launchServer() does not support Chromium-only option "${key}".`,
          retryable: false,
        });
      }
    }
  }
  if (
    options.proxy !== undefined &&
    (options.proxy.username !== undefined || options.proxy.password !== undefined)
  ) {
    throw new Error(
      'PlayRight: browserType.launchServer() does not support server-level proxy credentials (username/password); ' +
        'pass authenticated proxy settings per context via browser.newContext({ proxy }) instead.'
    );
  }
  if (
    options.executablePath !== undefined &&
    (typeof options.executablePath !== 'string' || !fsSync.existsSync(options.executablePath))
  ) {
    throw new Error(
      `PlayRight: browserType.launchServer() executablePath does not exist: ${String(options.executablePath)}`
    );
  }
  const timeoutMs = validateOptionTimeout(options.timeout, 'browserType.launchServer');
  const deadlineAt = timeoutMs !== undefined ? Date.now() + timeoutMs : undefined;

  const port = options.port ?? 0;
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error(
      `PlayRight: browserType.launchServer() port must be an integer between 0 and 65535, got ${String(options.port)}`
    );
  }

  let host = '127.0.0.1';
  let explicitNonLoopback = false;
  if (options.host !== undefined) {
    if (
      typeof options.host !== 'string' ||
      options.host.trim().length === 0 ||
      /[\s\x00-\x1f\x7f]/.test(options.host)
    ) {
      throw new Error(
        `PlayRight: browserType.launchServer() host must be a non-empty hostname or IP address`
      );
    }
    host = options.host.trim();
    explicitNonLoopback = !isLoopbackHost(host);
  }

  const { wsPath, token } = normalizeAndValidateWsPath(options.wsPath);
  if (explicitNonLoopback && options.wsPath !== undefined && token.length < 16) {
    console.error(
      '[playright] warning: launchServer() bound to non-loopback host with a short custom wsPath (<16 chars); ' +
        'use a high-entropy wsPath or omit it to auto-generate a 256-bit token.'
    );
  }

  const bareHost = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
  const listenAddr = bareHost.includes(':') ? `[${bareHost}]:${port}` : `${bareHost}:${port}`;

  const daemonEnv: Record<string, string | undefined> = {
    ...buildLaunchOptionsEnvOverrides(options),
    PLAYRIGHT_DAEMON_LISTEN: listenAddr,
    PLAYRIGHT_TCP_READONLY_LIFECYCLE: '1',
    PLAYRIGHT_SERVER_ENGINE: engine,
    ...(explicitNonLoopback ? { PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND: '1' } : {}),
  };

  const daemon = await spawnPrivateDaemon({
    env: daemonEnv,
    daemonToken: token,
    deadlineAt,
    phase: 'starting BrowserServer playrightd',
    methodName: 'browserType.launchServer',
    waitForRemoteAddr: true,
  });

  let wsEndpoint: string;
  try {
    const rawBoundAddr = await fs.readFile(path.join(daemon.runtimeDir, 'remote.addr'), 'utf8');
    const bound = parseBoundRemoteAddr(rawBoundAddr);
    wsEndpoint = `ws://${bound.displayHost}:${bound.port}${wsPath}`;

    // Warm up the requested engine via private UDS so unavailable engines fail fast.
    const warmupClient = new DaemonSocketClient(daemon.endpointKey);
    try {
      const leaseResp = await warmupClient.send(
        'default',
        'lease_test_context',
        {
          engine,
          ...(options.proxy ? { proxy: options.proxy } : {}),
        },
        {
          privileged: true,
          timeoutMs: remainingLaunchTimeout(
            deadlineAt,
            'warming up BrowserServer engine',
            'browserType.launchServer'
          ),
        }
      );
      const leased = leaseResp.data?.payload as
        | { session_id?: string; browser_version?: string | null }
        | undefined;
      if (leased?.browser_version) {
        setCachedBrowserVersion(engine, leased.browser_version);
      }
      if (leased?.session_id) {
        await warmupClient
          .send(leased.session_id, 'release_test_context', {}, { privileged: true, timeoutMs: 2_000 })
          .catch(() => undefined);
      }
    } finally {
      warmupClient.close();
    }
  } catch (err) {
    await daemon.killHard().catch(() => undefined);
    throw err;
  }

  const emitter = new SimpleEventEmitter();
  let closeEmitted = false;
  const emitCloseOnce = () => {
    if (closeEmitted) return;
    closeEmitted = true;
    emitter.emitEvent('close', []);
  };
  daemon.onExit(() => emitCloseOnce());

  const server: BrowserServer & AsyncDisposableCompat = {
    wsEndpoint: () => wsEndpoint,
    process: () => daemon.child as unknown as ChildProcessLike,
    close: async () => {
      await daemon.stopGraceful(5_000);
      emitCloseOnce();
    },
    kill: async () => {
      await daemon.killHard();
      emitCloseOnce();
    },
    on(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, false);
      return server;
    },
    once(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, true);
      return server;
    },
    off(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.removeEventListener(event, listener);
      return server;
    },
    addListener(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.addEventListener(event, listener, false);
      return server;
    },
    removeListener(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.removeEventListener(event, listener);
      return server;
    },
    prependListener(event: string, listener: (...args: unknown[]) => unknown) {
      emitter.prependEventListener(event, listener, false);
      return server;
    },
    removeAllListeners(event?: string) {
      emitter.removeAllEventListeners(event);
      return server;
    },
    listenerCount(event: string) {
      return emitter.listenerCount(event);
    },
    async [Symbol.asyncDispose](): Promise<void> {
      await server.close();
    },
  };

  return server;
}

async function connectRemoteBrowser(
  engine: EngineName | 'firefox',
  browserType: BrowserType,
  wsEndpointOrOpts: string | (ConnectOptions & { wsEndpoint: string }),
  options?: ConnectOptions
): Promise<Browser> {
  if (engine === 'firefox') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message:
        'UnsupportedByEngine: firefox.connect() is not supported by PlayRight yet (see issue #86). Use chromium.connect() or webkit.connect().',
      retryable: false,
    });
  }
  if (engine !== 'chromium' && engine !== 'webkit') {
    throw new PlayRightRpcError({
      code: 'UnsupportedByEngine',
      message: `UnsupportedByEngine: ${engine}.connect() is not supported.`,
      retryable: false,
    });
  }

  let rawEndpoint: unknown;
  let opts: ConnectOptions;
  if (typeof wsEndpointOrOpts === 'string') {
    rawEndpoint = wsEndpointOrOpts;
    opts = options ?? {};
    assertSupportedOptions('browserType.connect', opts);
  } else if (wsEndpointOrOpts && typeof wsEndpointOrOpts === 'object') {
    const rec = wsEndpointOrOpts as Record<string, unknown>;
    assertSupportedOptions('browserType.connect', stripObjectKey(rec, 'wsEndpoint'));
    rawEndpoint = rec.wsEndpoint;
    opts = wsEndpointOrOpts;
  } else {
    throw new Error(
      'PlayRight: browserType.connect() expected a wsEndpoint string or options object'
    );
  }

  const timeoutMs = validateOptionTimeout(opts.timeout, 'browserType.connect');
  const slowMo = validateOptionSlowMo(opts.slowMo, 'browserType.connect');
  const validatedHeaders = validateCdpHeaders(opts.headers, 'browserType.connect');
  const deadlineAt = timeoutMs !== undefined ? Date.now() + timeoutMs : undefined;

  if (typeof rawEndpoint !== 'string') {
    throw new Error('PlayRight: browserType.connect() requires a non-empty wsEndpoint');
  }
  const target = parseConnectEndpoint(rawEndpoint, validatedHeaders);
  const endpointKey = registerDaemonEndpoint({
    kind: 'tcp',
    host: target.host,
    port: target.port,
    token: target.token,
    displayUrl: target.displayUrl,
  });

  let onRemoteDisconnect: (() => void) | undefined;
  const client = new DaemonSocketClient(endpointKey, {
    onDisconnect: () => onRemoteDisconnect?.(),
  });

  let initialVersion = '';
  try {
    const statusResp = await client.send('default', 'status', undefined, {
      timeoutMs: remainingLaunchTimeout(
        deadlineAt,
        'connecting to remote BrowserServer',
        'browserType.connect'
      ),
    });
    const launchInfo = (
      statusResp.data?.payload as { launch_info?: { server_engine?: string } } | undefined
    )?.launch_info;
    const serverEngine = launchInfo?.server_engine;
    if (typeof serverEngine === 'string' && serverEngine.length > 0 && serverEngine !== engine) {
      throw new Error(
        `PlayRight: browserType.connect() engine mismatch: client requested "${engine}" but remote server is running "${serverEngine}"`
      );
    }

    const leaseResp = await client.send(
      'default',
      'lease_test_context',
      { engine },
      {
        privileged: true,
        timeoutMs: remainingLaunchTimeout(
          deadlineAt,
          'verifying remote browser engine',
          'browserType.connect'
        ),
      }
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
        .send(leased.session_id, 'release_test_context', {}, { privileged: true, timeoutMs: 2_000 })
        .catch(() => undefined);
    }
  } catch (err) {
    client.close();
    unregisterDaemonEndpoint(endpointKey);
    throw err;
  }

  const baseUseOpts: PlayRightUseOptions = {
    ...(slowMo !== undefined ? { launchOptions: { slowMo } } : {}),
  };

  return makeBrowser({
    client,
    socketPath: endpointKey,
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
    onClose: async () => {
      // Never shut down the remote BrowserServer; release only this client's endpoint handle.
      unregisterDaemonEndpoint(endpointKey);
    },
    onRemoteDisconnectSetup: (trigger) => {
      onRemoteDisconnect = () => {
        unregisterDaemonEndpoint(endpointKey);
        trigger();
      };
      client.setOnDisconnect(onRemoteDisconnect);
    },
  });
}

function makeBrowserType(engine: EngineName | 'firefox'): BrowserType {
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
    launchPersistentContext: (userDataDir: string, options?: LaunchPersistentContextOptions) =>
      launchPersistentBrowserContext(engine, bt, userDataDir, options),
    launchServer: (options?: LaunchServerOptions) => launchBrowserServer(engine, options),
    connect: (
      wsEndpointOrOpts: string | (ConnectOptions & { wsEndpoint: string }),
      options?: ConnectOptions
    ) => connectRemoteBrowser(engine, bt, wsEndpointOrOpts, options),
    connectOverCDP: (
      endpointURLOrOpts: string | (ConnectOverCDPOptions & { wsEndpoint?: string }),
      options?: ConnectOverCDPOptions
    ) => connectBrowserOverCDP(engine, bt, endpointURLOrOpts, options),
    executablePath: () => '',
  };
  return bt;
}

export const chromium: BrowserType = makeBrowserType('chromium');
export const webkit: BrowserType = makeBrowserType('webkit');
export const firefox: BrowserType = makeBrowserType('firefox');
