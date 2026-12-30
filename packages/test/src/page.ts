import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import path from 'node:path';
import {
  APIRequestContextImpl,
  contextCookieStore,
  createStandaloneRequestContext,
  jarCookieStore,
  type APIRequestContextInit,
  type RequestCookieStore,
} from './apiRequest.ts';
import { DownloadFeed } from './download.ts';
import {
  BROWSER_SERIALIZE_RESULT_EXPR,
  canWrapAsExpression,
  decodeEvaluateResult,
} from './evaluateCodec.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import type { HarRecorder } from './har.ts';
import type { BrowserContextImpl } from './browserContext.ts';
import {
  globToRegex,
  installSelectorShorthands,
  isPageBrand,
  normalizeFnSource,
  PAGE_BRAND,
  PollingFeed,
  SimpleEventEmitter,
  withoutStrict,
  type SelectorShorthandMethods,
} from './utils.ts';
import {
  buildDocumentResponse,
  buildNetworkResponse,
  DEFAULT_ACTION_TIMEOUT_MS,
  DEFAULT_NAVIGATION_TIMEOUT_MS,
  dispatchRouteIntercept,
  headerRecord,
  isNavInterruptedError,
  makeRequest,
  matchesUrlPattern,
  normalizeExtraHTTPHeaders,
  pageErrorFrom,
  resolveInitScriptSource,
  sameUrlMatcher,
  toCdpFetchPattern,
  viewportOf,
  type InterceptPayload,
  type ManagedRequest,
  type RouteEntry,
} from './networkTypes.ts';
import {
  DialogImpl,
  FileChooserImpl,
  JSHandleImpl,
  VideoImpl,
  WorkerImpl,
} from './pageObjects.ts';
export {
  APIRequestContextImpl,
  contextCookieStore,
  createStandaloneRequestContext,
  DialogImpl,
  FileChooserImpl,
  jarCookieStore,
  JSHandleImpl,
  PAGE_BRAND,
  VideoImpl,
  viewportOf,
  WorkerImpl,
  type APIRequestContextInit,
  type RequestCookieStore,
};
export { BrowserContextImpl } from './browserContext.ts';
import {
  containsJSHandle,
  dollarEvalOnHost,
  doubleDollarEvalOnHost,
  evalHandleOnHost,
  evalWithHandlesOnHost,
  queryHandleOnHost,
  queryHandlesOnHost,
  waitForSelectorOnHost,
  type HandleHost,
} from './handles.ts';
import {
  FrameTree,
  type DaemonFrameSnapshot,
  type FrameLifecycleEvent,
  type UrlMatcher,
} from './frame.ts';
import {
  abortableDelay,
  DaemonSocketClient,
  isPlayRightRpcError,
  isTestAbortedError,
  onPageUrl,
  raceTestAbort,
  TimeoutError,
} from './ipc.ts';
import { instrumentApi } from './apiCall.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import {
  buildScreenshotQuery,
  FrameLocatorImpl,
  isLocatorLike,
  LocatorImpl,
  type LocatorHandlerHooks,
} from './locator.ts';
import type { WsRouteManager } from './ws_route.ts';
import type {
  AddLocatorHandlerOptions,
  AddScriptTagOptions,
  AddStyleTagOptions,
  APIRequestContext,
  AriaRole,
  BinaryBuffer,
  BindingSource,
  BrowserContext,
  ByRoleOptions,
  Clock,
  ConsoleMessage,
  Dialog,
  DialogType,
  Download,
  DragToOptions,
  ElementHandle,
  EmulateMediaOptions,
  ExposeBindingOptions,
  FileChooser,
  ForceTimeoutOptions,
  Frame,
  FrameLocator,
  JSHandle,
  Keyboard,
  LoadState,
  Locator,
  LocatorFilterOptions,
  Mouse,
  Page,
  PdfOptions,
  Request,
  Response,
  Route,
  RouteFromHAROptions,
  ScreenshotOptions,
  TimeoutOption,
  Touchscreen,
  Video,
  ViewportSize,
  WaitForEventOptions,
  WaitForFunctionOptions,
  WaitForSelectorOptions,
  WebSocketRoute,
  Worker,
} from './types.ts';

export function isPageLike(val: unknown): val is PageImpl {
  return val instanceof PageImpl || isPageBrand(val);
}

export interface PageInitOptions {
  baseURL?: string;
  actionTimeout?: number;
  navigationTimeout?: number;
  settleMode?: string;
  ownsClient?: boolean;
  isPrimary?: boolean;
  /** Whether `page.close()` sends `close_session` even when `isPrimary` is true (e.g. discovered CDP tabs). */
  closeSessionOnClose?: boolean;
  /** The viewport the daemon reported for the session. */
  viewport?: ViewportSize | null;
  /** The page that opened this popup, if any. */
  opener?: PageImpl | null;
  /** Target `.webm` video file path when video recording is active for this page. */
  videoPath?: string | null;
  /** Per-action slowMo delay in milliseconds (`launchOptions.slowMo`). */
  slowMo?: number;
  /** Whether selector shorthands & handle queries enforce strict mode by default. */
  strictSelectors?: boolean;
}

interface LocatorHandlerEntry {
  locator: LocatorImpl;
  chainKey: string;
  handler: (locator: Locator) => Promise<void> | void;
  noWaitAfter: boolean;
  remainingTimes: number | undefined;
  runningPromise: Promise<void> | null;
}

export class PageImpl implements Page {
  readonly [PAGE_BRAND] = true;
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  readonly baseURL?: string;
  private readonly initialActionTimeout?: number;
  private readonly initialNavigationTimeout?: number;
  private defaultTimeoutOverride?: number;
  private defaultNavigationTimeoutOverride?: number;
  readonly settleMode: string;
  readonly socketPath: string;
  readonly initOptions: PageInitOptions;
  private readonly ownsClient: boolean;
  readonly isPrimary: boolean;
  readonly closeSessionOnClose: boolean;
  private currentUrl = 'about:blank';
  /** Sequence of the latest `page_url` stamp applied (see `onPageUrl`). */
  private pageUrlSeq = 0;
  private closed = false;
  private browserContext!: BrowserContextImpl;
  private routes: RouteEntry[] = [];
  private harRecorders: HarRecorder[] = [];
  private routeClient: DaemonSocketClient | null = null;
  /**
   * Sends route patterns only. The daemon answers one request at a time per connection: the
   * route loop's connection is held by a poll, and the page's by an action or a navigation that
   * may be waiting for the very request a route handler is handling (and changing routes).
   */
  private routeControlClient: DaemonSocketClient | null = null;
  private routeLoopActive = false;
  private dialogPollClient: DaemonSocketClient | null = null;
  private dialogControlClient: DaemonSocketClient | null = null;
  private dialogLoopActive = false;
  private dialogEnablePromise: Promise<void> | null = null;
  private dialogWaiters: Array<(dialog: Dialog) => void> = [];
  private fileChooserPollClient: DaemonSocketClient | null = null;
  private fileChooserControlClient: DaemonSocketClient | null = null;
  private fileChooserLoopActive = false;
  private fileChooserEnablePromise: Promise<void> | null = null;
  private fileChooserToggleChain: Promise<void> = Promise.resolve();
  private fileChooserWaiters: Array<(fileChooser: FileChooser) => Promise<void> | void> = [];
  private exposedBindings: Map<
    string,
    {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      callback: (source: BindingSource, ...args: any[]) => any;
      needsHandle: boolean;
      fromContext: boolean;
    }
  > = new Map();
  private bindingPollClient: DaemonSocketClient | null = null;
  private bindingControlClient: DaemonSocketClient | null = null;
  private wsRouteManager: WsRouteManager | null = null;
  private wsRouteManagerPromise: Promise<WsRouteManager> | null = null;
  private wsRouteInstalled = false;
  private wsRouteInstallPromise: Promise<void> | null = null;
  private wsRouteInitScriptAdded = false;
  private wsRouteInitScriptPromise: Promise<void> | null = null;
  private bindingLoopActive = false;
  private knownWorkers: Map<string, WorkerImpl> = new Map();
  private readonly workerFeed: PollingFeed;
  /** Per-request identity registry (`request_id -> ManagedRequest`), bounded to 4,000 entries. */
  private readonly requestsById = new Map<string, ManagedRequest>();
  private readonly requestNavEpochById = new Map<string, number>();
  private navEpoch = 0;
  private readonly recordedConsoleMessages: ConsoleMessage[] = [];
  private readonly recordedPageErrors: Error[] = [];
  private readonly recordedRequests: Request[] = [];
  private readonly openerPage: PageImpl | null = null;
  private popupClient: DaemonSocketClient | null = null;
  private popupLoopActive = false;
  private popupWaiters: Array<(page: Page) => void> = [];
  private readonly emitter = new SimpleEventEmitter();
  private locatorHandlers: LocatorHandlerEntry[] = [];
  private activeLocatorHandlerEntry: LocatorHandlerEntry | null = null;
  private lastWaitResponseSeq = 0;
  private lastWaitRequestSeq = 0;
  private claimedResponseSeqs = new Set<number>();
  private claimedRequestSeqs = new Set<number>();
  private cachedRootLocator: LocatorImpl | null = null;

  /** The size the engine emulates, kept in sync by `setViewportSize`. */
  private viewport: ViewportSize | null = null;
  private readonly videoImpl: VideoImpl | null;
  private videoStopPromise: Promise<void> | null = null;

  readonly keyboard: Keyboard;
  readonly mouse: Mouse;
  readonly touchscreen: Touchscreen;

  constructor(
    client: DaemonSocketClient,
    socketPath: string,
    sessionId: string,
    options: PageInitOptions
  ) {
    this.client = client;
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.initOptions = {
      baseURL: options.baseURL,
      actionTimeout: options.actionTimeout,
      navigationTimeout: options.navigationTimeout,
      settleMode: options.settleMode,
      slowMo: options.slowMo,
      strictSelectors: options.strictSelectors,
    };
    if (options.slowMo && options.slowMo > 0) {
      this.client.setSessionSlowMo(sessionId, options.slowMo);
    }
    this.baseURL = options.baseURL;
    this.initialActionTimeout = options.actionTimeout;
    this.initialNavigationTimeout = options.navigationTimeout;
    // Unset: wait like Playwright (see `PlayRightUseOptions.settleMode`).
    this.settleMode = options.settleMode ?? 'navigation';
    this.ownsClient = !!options.ownsClient;
    this.isPrimary = options.isPrimary !== false;
    this.closeSessionOnClose = options.closeSessionOnClose ?? !this.isPrimary;
    this.openerPage = options.opener ?? null;
    this.viewport = viewportOf(options.viewport);
    this.videoImpl = options.videoPath ? new VideoImpl(options.videoPath) : null;
    this.workerFeed = new PollingFeed({
      socketPath,
      isClosed: () => this.closed,
      onPoll: async (feed) => {
        const resp = await feed.send(this.sessionId, 'list_workers');
        this.reconcileWorkers(resp.data?.payload);
      },
      onStateChange: () => this.syncSessionHook(),
    });
    this.consoleFeed = new PollingFeed({
      socketPath,
      isClosed: () => this.closed,
      onStart: async (feed, fromStart) => {
        if (fromStart) return;
        const list = await this.readConsole(feed);
        for (const ev of list) this.consoleSeq = Math.max(this.consoleSeq, ev.seq);
      },
      onPoll: (feed) => this.deliverConsole(feed),
      onStateChange: () => this.syncSessionHook(),
    });
    this.networkFeed = new PollingFeed({
      socketPath,
      isClosed: () => this.closed,
      onStart: async (feed, fromStart) => {
        if (fromStart) return;
        const list = await this.readNetwork(feed, this.networkSeq);
        for (const ev of list) this.networkSeq = Math.max(this.networkSeq, ev.seq);
      },
      onPoll: (feed) => this.deliverNetwork(feed),
      onStateChange: () => this.syncSessionHook(),
    });
    this.frameFeed = new PollingFeed({
      socketPath,
      isClosed: () => this.closed,
      onStart: async (feed, fromStart) => {
        if (fromStart) return;
        const list = await this.readFrameEvents(feed, this.frameSeq);
        const tree = this.frameTreeOf();
        for (const ev of list) {
          this.frameSeq = Math.max(this.frameSeq, ev.seq);
          tree.applyEvent(ev.kind);
        }
        // Seed from daemon snapshot via the dedicated feed socket (never `this.client`,
        // whose `before` hook awaits `frameFeed.waitReady()` and would deadlock) so frames
        // attached before any ring eviction are present when `framedetached` arrives.
        const snapResp = await feed
          .send(this.sessionId, 'list_frames', {}, { privileged: true })
          .catch(() => null);
        const snap = snapResp?.data?.payload;
        if (Array.isArray(snap) && snap.length > 0) {
          tree.applySnapshot(snap as DaemonFrameSnapshot[]);
        }
      },
      onPoll: (feed) => this.deliverFrames(feed),
      onStateChange: () => this.syncSessionHook(),
    });
    // Like Playwright, `page.url()` follows navigations the page makes on its own (a redirect
    // after an async request, the History API), not only those of our commands.
    onPageUrl(sessionId, {
      listener: (url, seq) => {
        if (seq > this.pageUrlSeq) {
          this.pageUrlSeq = seq;
          this.currentUrl = url;
        }
      },
      refresh: () => this.client.send(this.sessionId, 'ping'),
    });

    this.keyboard = {
      press: async (key: string) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'press', {
          key,
          snap: false,
          strict_settle: false,
          timeout_ms: this.defaultTimeout === 0 ? 300_000 : this.defaultTimeout,
          ...(this.settleMode === 'navigation' ? { settle_mode: 'navigation' } : {}),
        });
        const cap = resp.data?.payload as { url?: string } | undefined;
        if (cap?.url) {
          this.currentUrl = cap.url;
        }
      },
      type: async (text: string, opts?: { delay?: number }) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'keyboard_type', {
          text,
          delay_ms: opts?.delay ?? 0,
        });
        const ack = resp.data?.payload as { message?: string } | undefined;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
      down: async (key: string) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'keyboard_down', { key });
      },
      up: async (key: string) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'keyboard_up', { key });
      },
      insertText: async (text: string) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'keyboard_insert_text', { text });
      },
    };

    this.mouse = {
      move: async (x: number, y: number, opts?: { steps?: number }) => {
        await this.client.send(this.sessionId, 'mouse_move', { x, y, steps: opts?.steps ?? 1 });
      },
      down: async (opts?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'mouse_down', {
          button: opts?.button ?? 'left',
          click_count: opts?.clickCount ?? 1,
        });
      },
      up: async (opts?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'mouse_up', {
          button: opts?.button ?? 'left',
          click_count: opts?.clickCount ?? 1,
        });
        const ack = resp.data?.payload as { message?: string } | undefined;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
      wheel: async (deltaX: number, deltaY: number) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'mouse_wheel', { delta_x: deltaX, delta_y: deltaY });
      },
      click: async (
        x: number,
        y: number,
        opts?: { button?: 'left' | 'right' | 'middle'; clickCount?: number; delay?: number }
      ) => {
        await this.waitDialogReady();
        const button = opts?.button ?? 'left';
        const clickCount = opts?.clickCount ?? 1;
        const delay = opts?.delay ?? 0;
        if (delay > 0) {
          await this.mouse.move(x, y);
          for (let i = 1; i <= Math.max(1, clickCount); i++) {
            await this.mouse.down({ button, clickCount: i });
            await abortableDelay(delay);
            await this.mouse.up({ button, clickCount: i });
          }
          return;
        }
        const resp = await this.client.send(this.sessionId, 'mouse_click_at', {
          x,
          y,
          click_count: clickCount,
          button,
        });
        const ack = resp.data?.payload as { message?: string } | undefined;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
      dblclick: async (
        x: number,
        y: number,
        opts?: { button?: 'left' | 'right' | 'middle'; delay?: number }
      ) => {
        await this.waitDialogReady();
        const button = opts?.button ?? 'left';
        const delay = opts?.delay ?? 0;
        if (delay > 0) {
          await this.mouse.move(x, y);
          await this.mouse.down({ button, clickCount: 1 });
          await abortableDelay(delay);
          await this.mouse.up({ button, clickCount: 1 });
          await this.mouse.down({ button, clickCount: 2 });
          await abortableDelay(delay);
          await this.mouse.up({ button, clickCount: 2 });
          return;
        }
        const resp = await this.client.send(this.sessionId, 'mouse_click_at', {
          x,
          y,
          click_count: 2,
          button,
        });
        const ack = resp.data?.payload as { message?: string } | undefined;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
    };
    this.touchscreen = {
      tap: async (x: number, y: number) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'touchscreen_tap', { x, y });
        const ack = resp.data?.payload as { message?: string } | undefined;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
    };
  }

  setBrowserContext(ctx: BrowserContextImpl): void {
    this.browserContext = ctx;
  }

  setKnownUrl(url: string): void {
    this.currentUrl = url;
  }

  context(): BrowserContext {
    return this.browserContext;
  }

  /** The browser context's API request context: shares its cookies, as in Playwright. */
  get request(): APIRequestContext {
    return this.browserContext.request;
  }

  /** The browser context's clock, as in Playwright. */
  get clock(): Clock {
    return this.browserContext.clock;
  }

  /**
   * Evaluates `script` in the main world of the main frame and every attached child frame
   * (same-origin and cross-origin OOPIFs) concurrently. Ignores only explicit frame/target-gone
   * transport errors; rethrows genuine JS evaluation errors (`ScriptEvaluationError`).
   */
  async evaluateInAllFramesMainWorld(
    script: string,
    awaitPromise: boolean,
    timeoutMs = 10_000
  ): Promise<void> {
    if (this.closed) return;
    await this.frameTreeOf()
      .refresh()
      .catch(() => {});
    const liveFrames = this.frameTreeOf()
      .frames()
      .filter((f) => !f.isDetached());
    const isBenignFrameGone = (err: unknown): boolean => {
      const msg = err instanceof Error ? err.message : String(err);
      // WebKit reports a removed WKFrameInfo as `ScriptEvaluationError: Unable to execute
      // JavaScript: Target frame could not be found in the page`.
      if (/Target frame could not be found/i.test(msg)) return true;
      if (
        isPlayRightRpcError(err) &&
        (err.code === 'SCRIPT_EVALUATION_ERROR' || err.code === 'ScriptEvaluationError')
      ) {
        return false;
      }
      return /detached|not found|target closed|context.*destroyed|execution context|main world execution context unavailable|session.*closed|not live|frame.*gone|invalid frame/i.test(
        msg
      );
    };
    const targets = liveFrames.length > 0 ? liveFrames : [this.frameTreeOf().main];
    await Promise.all(
      targets.map(async (frame) => {
        try {
          if (frame === this.frameTreeOf().main) {
            await this.client.send(
              this.sessionId,
              'eval',
              { expression: script, timeout_ms: timeoutMs },
              { timeoutMs: timeoutMs + 5_000 }
            );
          } else {
            await this.client.send(
              this.sessionId,
              'eval_in_frame',
              {
                frame_id: (frame as { frameId?: string }).frameId,
                expression: script,
                await_promise: awaitPromise,
                timeout_ms: timeoutMs,
                main_world: true,
              },
              { timeoutMs: timeoutMs + 5_000 }
            );
          }
        } catch (err) {
          if (!isBenignFrameGone(err)) throw err;
        }
      })
    );
  }

  private frameTree: FrameTree | null = null;

  private frameTreeOf(): FrameTree {
    this.frameTree ??= new FrameTree({
      page: () => this,
      listFrames: async () => {
        const resp = await this.client.send(this.sessionId, 'list_frames');
        const list = resp.data?.payload;
        return Array.isArray(list) ? (list as DaemonFrameSnapshot[]) : [];
      },
      evalInFrame: async (frameId, expression, awaitPromise, timeoutMs) => {
        const resp = await this.client.send(this.sessionId, 'eval_in_frame', {
          frame_id: frameId,
          expression,
          await_promise: awaitPromise,
          ...(timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}),
        });
        return resp.data?.payload;
      },
      navigateFrame: async (frameId, url, waitUntil, timeoutMs, referer) => {
        const resp = await this.client.send(this.sessionId, 'navigate_frame', {
          frame_id: frameId,
          url,
          ...(waitUntil !== undefined ? { wait_until: waitUntil } : {}),
          ...(timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}),
          ...(referer !== undefined ? { referer } : {}),
        });
        const payload = resp.data?.payload as { url?: string } | undefined;
        return { url: typeof payload?.url === 'string' ? payload.url : url };
      },
      waitForFrameLoadState: async (frameId, state, timeoutMs) => {
        await this.client.send(this.sessionId, 'wait_for_frame_load_state', {
          frame_id: frameId,
          state,
          ...(timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}),
        });
      },
      matchesUrl: matchesUrlPattern,
      defaultTimeout: () => this.defaultTimeout,
      resolveNavTimeout: (override?: number) => this.resolveNavTimeout(override),
      handleHost: () => this.handleHost(),
    });
    return this.frameTree;
  }

  private cachedHandleHost: HandleHost | null = null;

  isStrictSelectors(): boolean {
    return !!this.initOptions.strictSelectors;
  }

  private handleHost(): HandleHost {
    this.cachedHandleHost ??= {
      client: this.client,
      sessionId: this.sessionId,
      page: () => this,
      defaultTimeout: () => this.defaultTimeout,
      strictSelectors: () => this.isStrictSelectors(),
      waitDialogReady: () => this.waitDialogReady(),
      syncUrlBestEffort: async () => {
        try {
          const uResp = await this.client.send(this.sessionId, 'locator_query', {
            query: { query: 'page_url' },
          });
          if (uResp.data?.payload) {
            this.currentUrl = String(uResp.data.payload);
          }
        } catch {
          // Best-effort URL sync
        }
      },
      resolveFrameById: (frameId) => {
        const tree = this.frameTreeOf();
        if (!frameId || frameId === 'main' || frameId === tree.main.frameId) {
          return tree.main;
        }
        return tree.frames().find((f) => (f as { frameId?: string }).frameId === frameId) ?? tree.main;
      },
      resolveContentFrame: async (info) => {
        const tree = this.frameTreeOf();
        await tree.refresh().catch(() => {});
        const frames = tree.frames().filter((f) => f !== tree.main);
        if (info.name) {
          const byName = frames.find((f) => f.name() === info.name);
          if (byName) return byName;
        }
        if (info.id) {
          const byId = frames.find((f) => f.name() === info.id);
          if (byId) return byId;
        }
        if (info.src) {
          const byUrl = frames.find((f) => f.url() === info.src || f.url().endsWith(info.src!));
          if (byUrl) return byUrl;
        }
        return frames.length === 1 ? frames[0] : null;
      },
    };
    return this.cachedHandleHost;
  }

  /**
   * After a navigation, refresh frames, dedicated workers, and service workers so synchronous
   * `frames()` / `frame()` / `mainFrame()` / `workers()` / `context.serviceWorkers()` see the
   * new document immediately. Reuses existing UDS clients (0 ephemeral sockets) and is bounded
   * so a page held by a dialog cannot stall navigation.
   */
  private async refreshFramesAfterNavigation(): Promise<void> {
    const refresh = this.frameTreeOf().refresh().catch(() => {});
    const workers = this.syncWorkers().catch(() => {});
    const sw = this.browserContext?.syncServiceWorkers().catch(() => {}) ?? Promise.resolve();
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        Promise.all([refresh, workers, sw]),
        new Promise<void>((r) => {
          timer = setTimeout(r, 300);
        }),
      ]);
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }
  }

  /** The main frame; its URL and title come from the last frame snapshot. */
  mainFrame(): Frame {
    return this.frameTreeOf().main;
  }

  /**
   * Frames reachable from the page (same-origin frames; a cross-origin one is listed without
   * its children). Synchronous as in Playwright: returns the last snapshot and refreshes it.
   */
  frames(): Frame[] {
    return this.frameTreeOf().frames();
  }

  frame(selector: string | { name?: string; url?: string | RegExp | ((url: URL) => boolean) }): Frame | null {
    return this.frameTreeOf().frame(selector);
  }

  isClosed(): boolean {
    return this.closed;
  }

  async waitDialogReady(): Promise<void> {
    if (this.dialogEnablePromise) {
      await this.dialogEnablePromise;
    }
    if (this.fileChooserEnablePromise) {
      await this.fileChooserEnablePromise;
    }
  }

  private getOrCreateFileChooserControlClient(): DaemonSocketClient {
    if (!this.fileChooserControlClient) {
      this.fileChooserControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.fileChooserControlClient;
  }

  private hasFileChooserConsumers(): boolean {
    return this.emitter.hasListeners('filechooser') || this.fileChooserWaiters.length > 0;
  }

  private ensureFileChooserLoop(): Promise<void> {
    const ctrl = this.getOrCreateFileChooserControlClient();
    if (!this.fileChooserEnablePromise) {
      const enableOp = this.fileChooserToggleChain.then(() => {
        if (this.closed || !this.hasFileChooserConsumers()) return;
        return ctrl
          .send(this.sessionId, 'set_file_chooser_interception', { enabled: true })
          .then(() => undefined)
          .catch(() => undefined);
      });
      this.fileChooserToggleChain = enableOp;
      this.fileChooserEnablePromise = enableOp;
    }
    if (!this.fileChooserLoopActive && !this.closed) {
      this.fileChooserLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.fileChooserPollClient = pollClient;
      void this.runFileChooserLoop(pollClient);
    }
    return this.fileChooserEnablePromise;
  }

  private async runFileChooserLoop(pollClient: DaemonSocketClient): Promise<void> {
    try {
      await this.fileChooserEnablePromise;
    } catch {
      this.fileChooserLoopActive = false;
      pollClient.close();
      return;
    }
    while (
      this.fileChooserLoopActive &&
      !this.closed &&
      this.fileChooserPollClient === pollClient
    ) {
      try {
        const resp = await pollClient.send(this.sessionId, 'poll_file_chooser', {
          timeout_ms: 400,
        });
        if (
          !this.fileChooserLoopActive ||
          this.closed ||
          this.fileChooserPollClient !== pollClient
        ) {
          break;
        }
        const payload = resp.data?.payload as
          | {
              chooser_id: string;
              is_multiple: boolean;
              selector?: string | null;
            }
          | null
          | undefined;
        if (!payload || !payload.chooser_id) {
          if (!this.hasFileChooserConsumers()) break;
          continue;
        }

        const fileChooser = new FileChooserImpl(
          this.getOrCreateFileChooserControlClient(),
          this.sessionId,
          this,
          payload
        );
        const waiters = [...this.fileChooserWaiters];
        for (const waiter of waiters) {
          try {
            await Promise.resolve(waiter(fileChooser));
          } catch {
            // Handled inside waitForEvent fail()
          }
        }
        await this.emitter.emitEventAsync('filechooser', [fileChooser]);
        if (!this.hasFileChooserConsumers()) {
          this.stopFileChooserLoop();
          break;
        }
      } catch {
        break;
      }
    }
    if (this.fileChooserPollClient === pollClient) {
      this.fileChooserLoopActive = false;
      this.fileChooserPollClient = null;
    }
    pollClient.close();
  }

  private stopFileChooserLoop(): void {
    this.fileChooserEnablePromise = null;
    // Do not close fileChooserPollClient while poll_file_chooser may be in flight:
    // closing it mid-poll leaves an orphaned daemon poll that steals the next
    // fileChooserOpened event. The loop exits cleanly when its current poll returns
    // and no consumers remain, or reuses the same pollClient if a new consumer arrives.
    const ctrl = this.fileChooserControlClient;
    if (ctrl) {
      const disableOp = this.fileChooserToggleChain.then(() => {
        if (this.closed || this.hasFileChooserConsumers()) return;
        return ctrl
          .send(this.sessionId, 'set_file_chooser_interception', { enabled: false })
          .then(() => undefined)
          .catch(() => undefined);
      });
      this.fileChooserToggleChain = disableOp;
    }
  }

  private hasWorkerListeners(): boolean {
    if (this.emitter.hasListeners('worker')) {
      return true;
    }
    for (const w of this.knownWorkers.values()) {
      if (w.hasCloseListeners()) return true;
    }
    return false;
  }

  private ensureWorkerFeed(): void {
    this.workerFeed.ensure(true);
  }

  private stopWorkerFeed(): void {
    this.workerFeed.stop();
  }

  private async syncWorkers(): Promise<void> {
    if (this.closed) return;
    const sock = this.workerFeed.client ?? this.client;
    try {
      const resp = await sock.send(this.sessionId, 'list_workers');
      this.reconcileWorkers(resp.data?.payload);
    } catch {
      // Best-effort worker sync
    }
  }

  private flushWorkers(): Promise<void> {
    return this.workerFeed.flush();
  }

  private reconcileWorkers(raw: unknown): void {
    if (!Array.isArray(raw)) return;
    const liveIds = new Set<string>();
    const newlyAdded: WorkerImpl[] = [];
    for (const item of raw as Array<{ worker_id?: string; url?: string }>) {
      if (!item || typeof item.worker_id !== 'string' || !item.worker_id) continue;
      liveIds.add(item.worker_id);
      if (!this.knownWorkers.has(item.worker_id)) {
        const w = new WorkerImpl(
          this.client,
          this.sessionId,
          item.worker_id,
          typeof item.url === 'string' ? item.url : '',
          () => this.defaultTimeout,
          () => this.ensureWorkerFeed()
        );
        this.knownWorkers.set(item.worker_id, w);
        newlyAdded.push(w);
      }
    }
    for (const [id, worker] of [...this.knownWorkers.entries()]) {
      if (!liveIds.has(id)) {
        this.knownWorkers.delete(id);
        worker.markClosed();
      }
    }
    for (const w of newlyAdded) {
      this.emit('worker', w);
    }
  }

  async bringToFront(): Promise<void> {
    if (this.closed) {
      throw new Error('page.bringToFront: Target page, context or browser has been closed');
    }
    await this.client.send(this.sessionId, 'bring_to_front');
  }

  async opener(): Promise<Page | null> {
    if (this.closed || !this.openerPage || this.openerPage.isClosed()) {
      return null;
    }
    try {
      const hasOpener = await this.evaluate<boolean>('Boolean(window.opener)');
      if (!hasOpener) return null;
    } catch {
      if (this.closed) return null;
    }
    return this.openerPage.isClosed() ? null : this.openerPage;
  }

  workers(): Worker[] {
    if (!this.closed) {
      void this.syncWorkers();
    }
    return [...this.knownWorkers.values()];
  }

  private getOrCreateDialogControlClient(): DaemonSocketClient {
    if (!this.dialogControlClient) {
      this.dialogControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.dialogControlClient;
  }

  private getOrCreatePopupClient(): DaemonSocketClient {
    if (!this.popupClient) {
      this.popupClient = new DaemonSocketClient(this.socketPath);
    }
    return this.popupClient;
  }

  private hasPopupConsumers(): boolean {
    return (
      this.emitter.hasListeners('popup') ||
      this.popupWaiters.length > 0 ||
      this.browserContext.hasPageWaiters()
    );
  }

  ensurePopupLoop(): void {
    if (this.popupLoopActive || this.closed) return;
    this.popupLoopActive = true;
    const pollClient = this.getOrCreatePopupClient();
    void this.runPopupLoop(pollClient);
  }

  private async runPopupLoop(pollClient: DaemonSocketClient): Promise<void> {
    while (this.popupLoopActive && !this.closed && this.popupClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, 'wait_for_popup', {
          timeout_ms: 250,
        });
        if (!this.popupLoopActive || this.closed || this.popupClient !== pollClient) break;
        const payload = resp.data?.payload as
          | { session_id?: string; viewport?: unknown; video_path?: string | null }
          | null
          | undefined;
        if (payload?.session_id) {
          const child = await this.browserContext.attachChildSession(
            payload.session_id,
            viewportOf(payload.viewport),
            this,
            payload.video_path ?? null
          );
          const waiters = [...this.popupWaiters];
          this.popupWaiters = [];
          for (const waiter of waiters) {
            waiter(child);
          }
          this.emit('popup', child);
        }
        if (!this.hasPopupConsumers()) {
          break;
        }
      } catch {
        break;
      }
    }
    this.popupLoopActive = false;
    if (this.popupClient === pollClient) {
      this.popupClient = null;
    }
    pollClient.close();
  }

  private hasDialogConsumers(): boolean {
    return this.emitter.hasListeners('dialog') || this.dialogWaiters.length > 0;
  }

  private ensureDialogLoop(): Promise<void> {
    const ctrl = this.getOrCreateDialogControlClient();
    if (!this.dialogEnablePromise) {
      this.dialogEnablePromise = ctrl
        .send(this.sessionId, 'set_dialog_interception', { enabled: true })
        .then(() => undefined)
        .catch(() => undefined);
    }
    if (!this.dialogLoopActive && !this.closed) {
      this.dialogLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.dialogPollClient = pollClient;
      void this.runDialogLoop(pollClient);
    }
    return this.dialogEnablePromise;
  }

  private async runDialogLoop(pollClient: DaemonSocketClient): Promise<void> {
    try {
      await this.dialogEnablePromise;
    } catch {
      this.dialogLoopActive = false;
      pollClient.close();
      return;
    }
    while (this.dialogLoopActive && !this.closed && this.dialogPollClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, 'poll_dialog', {
          timeout_ms: 400,
        });
        if (!this.dialogLoopActive || this.closed || this.dialogPollClient !== pollClient) break;
        const payload = resp.data?.payload as
          | {
              dialog_id: string;
              dialog_type: DialogType;
              message: string;
              default_value?: string | null;
            }
          | null
          | undefined;
        if (!payload || !payload.dialog_id) continue;

        const dialog = new DialogImpl(
          this.getOrCreateDialogControlClient(),
          this.sessionId,
          payload
        );
        const waiters = [...this.dialogWaiters];
        this.dialogWaiters = [];
        const hadWaiter = waiters.length > 0;
        for (const waiter of waiters) {
          waiter(dialog);
        }
        await this.emitter.emitEventAsync('dialog', [dialog]);
        await dialog.waitSettled();
        if (!hadWaiter && !dialog.isHandled()) {
          try {
            if (dialog.type() === 'beforeunload') {
              await dialog.accept();
            } else {
              await dialog.dismiss();
            }
          } catch {
            // Ignore cleanup failure on closing session
          }
        }
      } catch {
        break;
      }
    }
    if (this.dialogPollClient === pollClient) {
      this.dialogLoopActive = false;
      this.dialogPollClient = null;
    }
    pollClient.close();
  }

  // --- page.on('console' | 'pageerror') -------------------------------------------------
  // The daemon already records what the page logs. Listeners are fed from that record: after
  // every command of this page (so a check written on the next line sees what the command
  // produced) and on a short timer for what the page logs on its own.
  private readonly consoleFeed: PollingFeed;
  private consoleSeq = 0;
  // --- page.on('request' | 'response' | 'requestfinished' | 'requestfailed') ------------
  private readonly networkFeed: PollingFeed;
  private networkSeq = 0;
  // --- page.on('frameattached' | 'framenavigated' | 'framedetached') --------------------
  private readonly frameFeed: PollingFeed;
  private frameSeq = 0;
  private downloadFeed: DownloadFeed | null = null;

  private hasDownloadConsumers(): boolean {
    return this.emitter.hasListeners('download');
  }

  private ensureDownloadFeed(): void {
    if (this.downloadFeed || this.closed) return;
    this.downloadFeed = new DownloadFeed(this.socketPath, this.sessionId, this, (d) => {
      this.emit('download', d);
      if (!this.hasDownloadConsumers()) this.stopDownloadFeed();
    });
  }

  private stopDownloadFeed(): void {
    this.downloadFeed?.stop();
    this.downloadFeed = null;
  }

  private async readConsole(feed: DaemonSocketClient): Promise<
    Array<{
      seq: number;
      kind: {
        type: string;
        message?: string;
        level?: string;
        args?: Array<{ value?: unknown; preview?: string; unserializable?: boolean }>;
        location?: { url?: string; line_number?: number; column_number?: number };
      };
    }>
  > {
    const resp = await feed.send(
      this.sessionId,
      'get_console',
      { errors_only: false, clear: false, limit: 1000 },
      { privileged: true }
    );
    const list = (resp.data?.payload ?? []) as Array<{
      seq: number;
      kind: {
        type: string;
        message?: string;
        level?: string;
        args?: Array<{ value?: unknown; preview?: string; unserializable?: boolean }>;
        location?: { url?: string; line_number?: number; column_number?: number };
      };
    }>;
    return [...list].sort((a, b) => a.seq - b.seq);
  }

  private syncSessionHook(): void {
    const hasConsole = this.consoleFeed.active;
    const hasNetwork = this.networkFeed.active;
    const hasWorkers = this.workerFeed.active;
    const hasFrames = this.frameFeed.active;
    if (!hasConsole && !hasNetwork && !hasWorkers && !hasFrames) {
      this.client.setSessionHook(this.sessionId, null);
      return;
    }
    this.client.setSessionHook(this.sessionId, {
      before: async () => {
        if (this.consoleFeed.active) await this.consoleFeed.waitReady();
        if (this.networkFeed.active) await this.networkFeed.waitReady();
        if (this.frameFeed.active) await this.frameFeed.waitReady();
      },
      after: async () => {
        if (this.consoleFeed.active) await this.consoleFeed.flush();
        if (this.networkFeed.active) await this.networkFeed.flush();
        if (this.workerFeed.active) await this.workerFeed.flush();
        if (this.frameFeed.active) await this.frameFeed.flush();
      },
    });
  }

  private ensureConsoleFeed(fromStart = false): void {
    this.consoleFeed.ensure(fromStart);
  }

  private flushConsole(): Promise<void> {
    return this.consoleFeed.flush();
  }

  private async deliverConsole(feed: DaemonSocketClient): Promise<void> {
    {
      const list = await this.readConsole(feed);
      for (const ev of list) {
        if (ev.seq <= this.consoleSeq) continue;
        this.consoleSeq = ev.seq;
        const text = ev.kind.message ?? '';
        const type =
          ev.kind.type === 'console_error'
            ? 'error'
            : ev.kind.type === 'console_warn'
              ? 'warning'
              : ev.kind.type === 'console_info'
                ? ev.kind.level || 'log'
                : null;
        if (type) {
          const rawArgs = Array.isArray(ev.kind.args) ? ev.kind.args : [];
          const argHandles: JSHandle[] = rawArgs.map(
            (a) => new JSHandleImpl(this, a.value, Boolean(a.unserializable), a.preview)
          );
          const loc = ev.kind.location;
          const location = {
            url: typeof loc?.url === 'string' ? loc.url : '',
            lineNumber: typeof loc?.line_number === 'number' ? loc.line_number : 0,
            columnNumber: typeof loc?.column_number === 'number' ? loc.column_number : 0,
          };
          const message: ConsoleMessage = {
            type: () => type,
            text: () => text,
            args: () => argHandles,
            location: () => ({ ...location }),
            page: () => this,
          };
          if (this.recordedConsoleMessages.length >= 500) this.recordedConsoleMessages.shift();
          this.recordedConsoleMessages.push(message);
          this.emit('console', message);
        } else if (ev.kind.type === 'uncaught_error') {
          const err = pageErrorFrom(text);
          if (this.recordedPageErrors.length >= 500) this.recordedPageErrors.shift();
          this.recordedPageErrors.push(err);
          this.emit('pageerror', err);
        }
      }
    }
  }

  private hasConsoleListeners(): boolean {
    return this.emitter.hasAnyListeners(['console', 'pageerror']);
  }

  private stopConsoleFeed(): void {
    this.consoleFeed.stop();
  }

  private async readNetwork(
    feed: DaemonSocketClient,
    sinceSeq: number
  ): Promise<Array<{ seq: number; kind: Record<string, unknown> }>> {
    const resp = await feed.send(
      this.sessionId,
      'get_network',
      {
        errors_only: false,
        clear: false,
        limit: 1000,
        since_seq: sinceSeq,
        include_started: true,
      },
      { privileged: true }
    );
    const list = (resp.data?.payload ?? []) as Array<{
      seq: number;
      kind: Record<string, unknown>;
    }>;
    return [...list].sort((a, b) => a.seq - b.seq);
  }

  private ensureNetworkFeed(fromStart = false): void {
    this.networkFeed.ensure(fromStart);
  }

  private flushNetwork(): Promise<void> {
    return this.networkFeed.flush();
  }

  private isIgnoredNetworkUrl(url: string, resourceType?: string): boolean {
    if (url.slice(0, 5).toLowerCase() === 'data:') return true;
    // Suppress only automatic browser `/favicon.ico` probes (resourceType 'other' or unknown);
    // explicit `fetch('/favicon.ico')`, XHR, `<img>`, or `page.goto('/favicon.ico')` remain visible.
    const rt = (resourceType ?? '').toLowerCase();
    if (rt !== '' && rt !== 'other') return false;
    try {
      return new URL(url).pathname === '/favicon.ico';
    } catch {
      return url.endsWith('/favicon.ico');
    }
  }

  private async deliverNetwork(feed: DaemonSocketClient): Promise<void> {
    const list = await this.readNetwork(feed, this.networkSeq);
    for (const ev of list) {
      if (ev.seq <= this.networkSeq) continue;
      this.networkSeq = ev.seq;
      const k = ev.kind;
      const reqUrl = String(k.url ?? '');
      const rt = typeof k.resource_type === 'string' ? k.resource_type : undefined;
      if (!reqUrl || this.isIgnoredNetworkUrl(reqUrl, rt)) continue;
      if (k.type === 'request_started') {
        const reqObj = this.makeStartedRequest(reqUrl, ev.seq, k);
        this.emit('request', reqObj);
      } else if (k.type === 'http_request' || k.type === 'http_failure') {
        const status = Number(k.status ?? 0);
        const resObj = this.makeNetworkResponse(reqUrl, status, k);
        const reqObj = resObj.request();
        this.emit('response', resObj);
        this.emit('requestfinished', reqObj);
      } else if (k.type === 'request_failed') {
        const errorText = String(k.error_text ?? 'failed');
        const reqObj = this.getOrCreateNetworkRequest(reqUrl, k);
        reqObj._setFailure({ errorText });
        this.emit('requestfailed', reqObj);
      }
    }
  }

  private hasNetworkListeners(): boolean {
    return this.emitter.hasAnyListeners([
      'request',
      'response',
      'requestfinished',
      'requestfailed',
    ]);
  }

  private stopNetworkFeed(): void {
    this.networkFeed.stop();
  }

  private async readFrameEvents(
    feed: DaemonSocketClient,
    sinceSeq: number
  ): Promise<Array<{ seq: number; kind: FrameLifecycleEvent }>> {
    const resp = await feed.send(
      this.sessionId,
      'get_frame_events',
      { since_seq: sinceSeq },
      { privileged: true }
    );
    const list = (resp.data?.payload ?? []) as Array<{
      seq: number;
      kind: FrameLifecycleEvent;
    }>;
    return [...list].sort((a, b) => a.seq - b.seq);
  }

  private ensureFrameFeed(fromStart = false): void {
    this.frameFeed.ensure(fromStart);
  }

  private flushFrames(): Promise<void> {
    return this.frameFeed.flush();
  }

  private async deliverFrames(feed: DaemonSocketClient): Promise<void> {
    const list = await this.readFrameEvents(feed, this.frameSeq);
    const tree = this.frameTreeOf();
    for (const ev of list) {
      if (ev.seq <= this.frameSeq) continue;
      this.frameSeq = ev.seq;
      const emitted = tree.applyEvent(ev.kind);
      if (emitted) {
        this.emit(emitted.event, emitted.frame);
      }
    }
  }

  private hasFrameListeners(): boolean {
    return this.emitter.hasAnyListeners([
      'frameattached',
      'framenavigated',
      'framedetached',
    ]);
  }

  private stopFrameFeed(): void {
    this.frameFeed.stop();
  }

  private emit(event: string, ...args: unknown[]): void {
    this.emitter.emitEvent(event, args, (ev) => {
      if ((ev === 'console' || ev === 'pageerror') && !this.hasConsoleListeners()) {
        this.stopConsoleFeed();
      }
      if (
        (ev === 'request' ||
          ev === 'response' ||
          ev === 'requestfinished' ||
          ev === 'requestfailed') &&
        !this.hasNetworkListeners()
      ) {
        this.stopNetworkFeed();
      }
      if (
        (ev === 'frameattached' || ev === 'framenavigated' || ev === 'framedetached') &&
        !this.hasFrameListeners()
      ) {
        this.stopFrameFeed();
      }
    });
  }

  private async currentNetworkSeq(): Promise<number> {
    try {
      const resp = await this.client.send(
        this.sessionId,
        'get_network',
        { errors_only: false, clear: false, limit: 200, include_started: true },
        { privileged: true }
      );
      const list = (resp.data?.payload as Array<{ seq?: number }>) ?? [];
      let maxSeq = 0;
      for (const ev of list) {
        if (typeof ev.seq === 'number' && ev.seq > maxSeq) {
          maxSeq = ev.seq;
        }
      }
      return maxSeq;
    } catch {
      return 0;
    }
  }

  private async syncTelemetryWatermark(): Promise<number> {
    const maxSeq = await this.currentNetworkSeq();
    this.lastWaitResponseSeq = maxSeq;
    this.lastWaitRequestSeq = maxSeq;
    this.claimedResponseSeqs.clear();
    this.claimedRequestSeqs.clear();
    return maxSeq;
  }

  get defaultTimeout(): number {
    return this.resolveActionTimeout();
  }

  get navigationTimeout(): number {
    return this.resolveNavigationTimeoutRaw();
  }

  setDefaultTimeout(timeout: number): void {
    this.defaultTimeoutOverride = timeout;
  }

  setDefaultNavigationTimeout(timeout: number): void {
    this.defaultNavigationTimeoutOverride = timeout;
  }

  hasExplicitActionTimeout(): boolean {
    if (this.defaultTimeoutOverride !== undefined) return true;
    if (this.browserContext) {
      if (this.browserContext.getDefaultTimeoutOverride() !== undefined) return true;
      if (this.browserContext.getInitialActionTimeout() !== undefined) return true;
    }
    return this.initialActionTimeout !== undefined;
  }

  /**
   * Resolves the action timeout following Playwright's precedence:
   * per-call option > page.setDefaultTimeout > context.setDefaultTimeout
   * > use.actionTimeout > fallback.
   */
  resolveActionTimeout(override?: number, fallback = DEFAULT_ACTION_TIMEOUT_MS): number {
    if (override !== undefined) return override;
    if (this.defaultTimeoutOverride !== undefined) return this.defaultTimeoutOverride;
    if (this.browserContext) {
      const ctxTimeout = this.browserContext.getDefaultTimeoutOverride();
      if (ctxTimeout !== undefined) return ctxTimeout;
      const ctxInitial = this.browserContext.getInitialActionTimeout();
      if (ctxInitial !== undefined) return ctxInitial;
    }
    if (this.initialActionTimeout !== undefined) {
      return this.initialActionTimeout;
    }
    return fallback;
  }

  /**
   * Resolves the navigation timeout following Playwright's exact precedence:
   * per-call option > page.setDefaultNavigationTimeout > page.setDefaultTimeout
   * > context.setDefaultNavigationTimeout > use.navigationTimeout
   * > context.setDefaultTimeout > fallback.
   * Note: config/use `actionTimeout` NEVER caps navigations (Playwright #20549).
   */
  private resolveNavigationTimeoutRaw(override?: number): number {
    if (override !== undefined) return override;
    if (this.defaultNavigationTimeoutOverride !== undefined) {
      return this.defaultNavigationTimeoutOverride;
    }
    if (this.defaultTimeoutOverride !== undefined) {
      return this.defaultTimeoutOverride;
    }
    if (this.browserContext) {
      const ctxNav = this.browserContext.getDefaultNavigationTimeoutOverride();
      if (ctxNav !== undefined) return ctxNav;
      const ctxInitialNav = this.browserContext.getInitialNavigationTimeout();
      if (ctxInitialNav !== undefined) return ctxInitialNav;
      const ctxDefault = this.browserContext.getDefaultTimeoutOverride();
      if (ctxDefault !== undefined) return ctxDefault;
    }
    if (this.initialNavigationTimeout !== undefined) {
      return this.initialNavigationTimeout;
    }
    return DEFAULT_NAVIGATION_TIMEOUT_MS;
  }

  private resolveNavTimeout(override?: number): number {
    const raw = this.resolveNavigationTimeoutRaw(override);
    return raw === 0 ? 300_000 : raw;
  }

  private resolveUrl(target: string): string {
    if (!this.baseURL) return target;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target)) return target;
    return new URL(target, this.baseURL).toString();
  }

  /**
   * The daemon's `wait_until` for a navigation: 'load' / 'domcontentloaded' / 'commit' return at
   * the load event, as Playwright does; 'smart' and 'networkidle' wait for the network and the
   * DOM to go quiet (nothing sent). Unset: 'load', unless `use.settleMode` is set, which keeps
   * the smart settle.
   */
  private navigationWaitUntil(
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle'
  ): { wait_until?: string } {
    const effective = waitUntil ?? (this.settleMode === 'navigation' ? 'load' : 'smart');
    return effective === 'load' || effective === 'domcontentloaded' || effective === 'commit'
      ? { wait_until: effective }
      : {};
  }

  async goto(
    url: string,
    options?: {
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
      timeout?: number;
      referer?: string;
    }
  ): Promise<Response | null> {
    assertSupportedOptions('page.goto', options);
    if (options?.referer !== undefined && /[\r\n\0]/.test(options.referer)) {
      throw new Error('Invalid referer header: must not contain CR, LF, or NUL characters');
    }
    await this.waitDialogReady();
    const navSinceSeq = await this.syncTelemetryWatermark();
    const navEpoch = ++this.navEpoch;
    const resolved = this.resolveUrl(url);
    const resp = await this.client.send(this.sessionId, 'open', {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
      ...(options?.referer !== undefined ? { referer: options.referer } : {}),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    await this.refreshFramesAfterNavigation();
    await this.hydrateNavigationNetwork(navSinceSeq, navEpoch);
    return this.makeDocumentResponse(cap?.http_status, navSinceSeq, navEpoch);
  }

  async reload(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null> {
    assertSupportedOptions('page.reload', options);
    const navSinceSeq = await this.currentNetworkSeq();
    const navEpoch = ++this.navEpoch;
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'reload',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    await this.hydrateNavigationNetwork(navSinceSeq, navEpoch);
    return this.makeDocumentResponse(cap?.http_status, navSinceSeq, navEpoch);
  }

  async setExtraHTTPHeaders(headers: Record<string, string>): Promise<void> {
    const copy = normalizeExtraHTTPHeaders('page.setExtraHTTPHeaders', headers);
    await this.client.send(this.sessionId, 'page_set_extra_headers', {
      headers: copy,
    });
  }

  async goBack(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null> {
    assertSupportedOptions('page.goBack', options);
    const navSinceSeq = await this.currentNetworkSeq();
    const navEpoch = ++this.navEpoch;
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'back',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    if (typeof cap?.http_status !== 'number') return null;
    await this.hydrateNavigationNetwork(navSinceSeq, navEpoch);
    return this.makeDocumentResponse(cap.http_status, navSinceSeq, navEpoch);
  }

  async goForward(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null> {
    assertSupportedOptions('page.goForward', options);
    const navSinceSeq = await this.currentNetworkSeq();
    const navEpoch = ++this.navEpoch;
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'forward',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    if (typeof cap?.http_status !== 'number') return null;
    await this.hydrateNavigationNetwork(navSinceSeq, navEpoch);
    return this.makeDocumentResponse(cap.http_status, navSinceSeq, navEpoch);
  }

  url(): string {
    return this.currentUrl;
  }

  async title(): Promise<string> {
    const resp = await this.client.send(this.sessionId, 'locator_query', {
      query: { query: 'page_title' },
    });
    return String(resp.data?.payload ?? '');
  }

  async content(): Promise<string> {
    const resp = await this.client.send(this.sessionId, 'locator_query', {
      query: { query: 'page_content' },
    });
    return String(resp.data?.payload ?? '');
  }

  async setContent(
    html: string,
    options?: {
      timeout?: number;
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    }
  ): Promise<void> {
    assertSupportedOptions('page.setContent', options);
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    await this.client.send(this.sessionId, 'set_content', {
      html,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    await this.refreshFramesAfterNavigation();
  }

  async setViewportSize(size: { width: number; height: number }): Promise<void> {
    await this.client.send(this.sessionId, 'set_viewport', {
      width: size.width,
      height: size.height,
    });
    // The daemon clamps each side to at least 1 px.
    this.viewport = { width: Math.max(1, size.width), height: Math.max(1, size.height) };
  }

  viewportSize(): ViewportSize | null {
    return viewportOf(this.viewport);
  }

  async evaluate<R, Arg = unknown>(
    fn: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    if (arg !== undefined && containsJSHandle(arg)) {
      return await evalWithHandlesOnHost<R, Arg>(this.handleHost(), fn, arg);
    }
    await this.waitDialogReady();
    const rawExpr =
      typeof fn === 'function'
        ? `(${normalizeFnSource(fn.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${fn})(${serializeEvaluateArg(arg)})`
          : fn;
    const wrapBox =
      typeof fn === 'function' || arg !== undefined || canWrapAsExpression(rawExpr);
    const expression = wrapBox
      ? `(async () => { const __v = await (${rawExpr}); const __u = typeof location === 'object' && location ? location.href : ''; return { __pr_wire: (${BROWSER_SERIALIZE_RESULT_EXPR})(__v), __pr_url: __u }; })()`
      : rawExpr;
    const urlBefore = this.currentUrl;
    const resp = await this.client.send(this.sessionId, 'eval', { expression });
    const rawPayload = resp.data?.payload;
    if (wrapBox && rawPayload && typeof rawPayload === 'object') {
      const box = rawPayload as {
        __pr_wire?: unknown;
        __pr_undef?: number;
        __pr_val?: R;
        __pr_url?: string;
      };
      if (
        typeof box.__pr_url === 'string' &&
        box.__pr_url &&
        (box.__pr_url !== urlBefore || this.currentUrl === urlBefore)
      ) {
        this.currentUrl = box.__pr_url;
      }
      if (typeof box.__pr_wire === 'string') {
        return decodeEvaluateResult(box.__pr_wire) as R;
      }
      if ('__pr_undef' in box) {
        return undefined as R;
      }
      if ('__pr_val' in box) {
        return box.__pr_val as R;
      }
    }
    return rawPayload as R;
  }

  async evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    return evalHandleOnHost<R, Arg>(this.handleHost(), pageFunction, arg);
  }

  async $(selector: string, options?: { strict?: boolean }): Promise<ElementHandle | null> {
    const host = this.handleHost();
    return queryHandleOnHost(host, selector, {
      strict: options?.strict ?? host.strictSelectors?.() ?? false,
    });
  }

  async $$(selector: string): Promise<ElementHandle[]> {
    return queryHandlesOnHost(this.handleHost(), selector);
  }

  async $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    return dollarEvalOnHost<R, Arg>(this.handleHost(), selector, pageFunction, arg);
  }

  async $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    return doubleDollarEvalOnHost<R, Arg>(this.handleHost(), selector, pageFunction, arg);
  }

  async waitForSelector(
    selector: string,
    options?: WaitForSelectorOptions
  ): Promise<ElementHandle | null> {
    assertSupportedOptions('page.waitForSelector', options);
    return waitForSelectorOnHost(this.handleHost(), selector, options);
  }

  waitForFunction<R, Arg>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg: Arg,
    options?: WaitForFunctionOptions
  ): Promise<JSHandle<Awaited<R>>>;
  waitForFunction<R = unknown>(
    pageFunction: (() => R | Promise<R>) | string,
    arg?: unknown,
    options?: WaitForFunctionOptions
  ): Promise<JSHandle<Awaited<R>>>;
  async waitForFunction<R = unknown, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: WaitForFunctionOptions
  ): Promise<JSHandle<Awaited<R>>> {
    const polling = options?.polling ?? 'raf';
    if (polling !== 'raf') {
      if (typeof polling !== 'number' || !Number.isFinite(polling) || polling <= 0) {
        throw new Error(
          typeof polling === 'number'
            ? `Cannot poll with non-positive interval: ${polling}`
            : `Unknown polling option: ${String(polling)}`
        );
      }
    }

    const rawTimeout = options?.timeout ?? this.defaultTimeout;
    const hasTimeout = rawTimeout !== 0;
    const timeoutLabel = Math.max(0, rawTimeout);
    const deadline = hasTimeout ? Date.now() + timeoutLabel : Infinity;
    const intervalMs = polling === 'raf' ? 16 : polling;

    const rawExpr =
      typeof pageFunction === 'function'
        ? `(${normalizeFnSource(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${pageFunction})(${serializeEvaluateArg(arg)})`
          : pageFunction;

    const buildExpression = (waitMs?: number) => {
      const awaitExpr =
        waitMs !== undefined
          ? `await new Promise((__res, __rej) => {
    let __settled = false;
    const __g = globalThis;
    const __setT = (__g.__prClock && __g.__prClock.builtins && __g.__prClock.builtins.setTimeout) || (__g.__pr_native && __g.__pr_native.setTimeout) || setTimeout;
    const __clrT = (__g.__prClock && __g.__prClock.builtins && __g.__prClock.builtins.clearTimeout) || (__g.__pr_native && __g.__pr_native.clearTimeout) || clearTimeout;
    const __t = __setT(() => { if (!__settled) { __settled = true; __res({ __pr_timeout: true }); } }, ${waitMs});
    Promise.resolve().then(() => (
${rawExpr}
    )).then(
      (__val) => { if (!__settled) { __settled = true; __clrT(__t); __res({ __pr_ok: true, __pr_v: __val }); } },
      (__err) => { if (!__settled) { __settled = true; __clrT(__t); __rej(__err); } }
    );
  })`
          : `{ __pr_ok: true, __pr_v: await (\n${rawExpr}\n  ) }`;
      return `(async () => {
  const __r = ${awaitExpr};
  if (__r && __r.__pr_timeout) return { __pr_timeout: true };
  const __v = __r.__pr_v;
  if (!__v) return { __pr_done: false };
  try {
    const __s = JSON.stringify(__v);
    if (__s === undefined) return { __pr_done: true, __pr_unserializable: true };
    return { __pr_done: true, __pr_val: JSON.parse(__s) };
  } catch {
    return { __pr_done: true, __pr_unserializable: true };
  }
})()`;
    };

    await this.waitDialogReady();

    while (true) {
      if (this.closed) {
        throw new Error('page.waitForFunction: Target page, context or browser has been closed');
      }

      const remaining = hasTimeout ? deadline - Date.now() : undefined;
      if (remaining !== undefined && remaining <= 0) {
        break;
      }

      const clampedRemaining = remaining !== undefined ? Math.max(1, Math.ceil(remaining)) : undefined;
      try {
        const resp = await this.client.send(this.sessionId, 'eval', {
          expression: buildExpression(clampedRemaining),
          ...(clampedRemaining !== undefined ? { timeout_ms: clampedRemaining } : {}),
        });
        const payload = resp.data?.payload as
          | {
              __pr_done?: boolean;
              __pr_timeout?: boolean;
              __pr_val?: Awaited<R>;
              __pr_unserializable?: boolean;
            }
          | null
          | undefined;
        if (payload && typeof payload === 'object' && payload.__pr_timeout) {
          break;
        }
        if (payload && typeof payload === 'object' && payload.__pr_done) {
          return new JSHandleImpl<Awaited<R>>(
            this,
            payload.__pr_val as Awaited<R>,
            !!payload.__pr_unserializable
          );
        }
      } catch (err) {
        if (this.closed) {
          throw new Error('page.waitForFunction: Target page, context or browser has been closed');
        }
        if (isTestAbortedError(err)) {
          throw err;
        }
        if (
          hasTimeout &&
          (Date.now() >= deadline ||
            (err instanceof Error && err.message.includes('evaluation did not finish within')))
        ) {
          break;
        }
        if (
          isNavInterruptedError(err) ||
          (err instanceof Error &&
            err.message.includes('Completion handler for function call is no longer reachable'))
        ) {
          const left = hasTimeout ? deadline - Date.now() : 25;
          if (hasTimeout && left <= 0) break;
          await abortableDelay(Math.min(25, Math.max(1, left)));
          continue;
        }
        throw err;
      }

      const left = hasTimeout ? deadline - Date.now() : intervalMs;
      if (hasTimeout && left <= 0) {
        break;
      }
      await abortableDelay(hasTimeout ? Math.min(intervalMs, left) : intervalMs);
    }

    throw new TimeoutError(`page.waitForFunction: Timeout ${timeoutLabel}ms exceeded.`);
  }

  async addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void> {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.client.send(this.sessionId, 'context_add_init_script', {
      script: resolved,
      page_only: true,
    });
  }

  hasExposedBinding(name: string): boolean {
    return this.exposedBindings.has(name);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async exposeFunction(name: string, callback: (...args: any[]) => any): Promise<void> {
    if (typeof callback !== 'function') {
      throw new Error('page.exposeFunction: callback must be a function');
    }
    await this.exposeBinding(name, (_source, ...args) => callback(...args));
  }

  async exposeBinding(
    name: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    callback: (source: BindingSource, ...args: any[]) => any,
    options?: ExposeBindingOptions
  ): Promise<void> {
    if (!name || typeof name !== 'string') {
      throw new Error('page.exposeBinding: name must be a non-empty string');
    }
    if (typeof callback !== 'function') {
      throw new Error('page.exposeBinding: callback must be a function');
    }
    if (this.exposedBindings.has(name)) {
      throw new Error(`Function "${name}" has been already registered`);
    }
    if (this.browserContext?.hasExposedBinding(name)) {
      throw new Error(`Function "${name}" has been already registered in the browser context`);
    }
    await this.registerExposedBinding(name, callback, !!options?.handle, false);
  }

  async registerExposedBinding(
    name: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    callback: (source: BindingSource, ...args: any[]) => any,
    needsHandle: boolean,
    fromContext: boolean
  ): Promise<void> {
    this.exposedBindings.set(name, { callback, needsHandle, fromContext });
    try {
      await this.client.send(this.sessionId, 'expose_binding', { name });
    } catch (err) {
      this.exposedBindings.delete(name);
      throw err;
    }
    this.ensureBindingLoop();
  }

  unregisterExposedBindingLocal(name: string): void {
    this.exposedBindings.delete(name);
  }

  private getOrCreateBindingControlClient(): DaemonSocketClient {
    if (!this.bindingControlClient) {
      this.bindingControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.bindingControlClient;
  }

  private ensureBindingLoop(): void {
    if (!this.bindingLoopActive && !this.closed) {
      this.bindingLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.bindingPollClient = pollClient;
      void this.runBindingLoop(pollClient);
    }
  }

  private stopBindingLoop(): void {
    this.bindingLoopActive = false;
    const bp = this.bindingPollClient;
    this.bindingPollClient = null;
    bp?.close();
    const bc = this.bindingControlClient;
    this.bindingControlClient = null;
    bc?.close();
  }

  private async runBindingLoop(pollClient: DaemonSocketClient): Promise<void> {
    while (
      this.bindingLoopActive &&
      !this.closed &&
      this.bindingPollClient === pollClient
    ) {
      try {
        const resp = await pollClient.send(this.sessionId, 'poll_exposed_binding', {
          timeout_ms: 400,
        });
        if (
          !this.bindingLoopActive ||
          this.closed ||
          this.bindingPollClient !== pollClient
        ) {
          break;
        }
        const payload = resp.data?.payload as
          | {
              call_id: string;
              name: string;
              args?: unknown[];
              is_main_frame?: boolean;
              frame_url?: string | null;
              frame_name?: string | null;
            }
          | null
          | undefined;
        if (!payload || !payload.call_id) continue;
        void this.handleExposedBindingCall(payload);
      } catch (err) {
        if (
          !this.bindingLoopActive ||
          this.closed ||
          this.bindingPollClient !== pollClient
        ) {
          break;
        }
        const msg = err instanceof Error ? err.message : String(err);
        if (/SessionNotFound|closed|aborted|ECONNREFUSED|ENOENT/i.test(msg)) {
          break;
        }
        await new Promise((r) => setTimeout(r, 50));
      }
    }
    if (this.bindingPollClient === pollClient) {
      this.bindingLoopActive = false;
      this.bindingPollClient = null;
    }
    pollClient.close();
  }

  private async resolveBindingFrame(
    isMainFrame: boolean,
    frameUrl: string | null | undefined,
    frameName: string | null | undefined
  ): Promise<Frame> {
    if (isMainFrame) return this.mainFrame();
    const matchIn = (all: Frame[]): Frame | undefined => {
      if (frameName) {
        const byName = all.find((f) => f !== this.mainFrame() && f.name() === frameName);
        if (byName) return byName;
      }
      if (frameUrl) {
        const byUrl = all.find((f) => f !== this.mainFrame() && f.url() === frameUrl);
        if (byUrl) return byUrl;
      }
      return undefined;
    };
    const cached = matchIn(this.frames());
    if (cached) return cached;
    await this.frameTreeOf().refresh().catch(() => undefined);
    return matchIn(this.frames()) ?? this.mainFrame();
  }

  private async handleExposedBindingCall(payload: {
    call_id: string;
    name: string;
    args?: unknown[];
    is_main_frame?: boolean;
    frame_url?: string | null;
    frame_name?: string | null;
  }): Promise<void> {
    const ctrl = this.getOrCreateBindingControlClient();
    const entry = this.exposedBindings.get(payload.name);
    if (!entry) {
      await ctrl
        .send(this.sessionId, 'resolve_exposed_binding', {
          call_id: payload.call_id,
          has_result: false,
          error: `Function "${payload.name}" is not registered`,
        })
        .catch(() => undefined);
      return;
    }

    const rawArgs = Array.isArray(payload.args) ? payload.args : [];
    const decodedArgs = rawArgs.map((v) => {
      if (
        v !== null &&
        typeof v === 'object' &&
        !Array.isArray(v) &&
        (v as Record<string, unknown>).__pr_undef === true &&
        Object.keys(v as Record<string, unknown>).length === 1
      ) {
        return undefined;
      }
      return v;
    });

    const frame = await this.resolveBindingFrame(
      payload.is_main_frame !== false,
      payload.frame_url,
      payload.frame_name
    );
    const source: BindingSource = {
      context: this.browserContext,
      page: this,
      frame,
    };

    try {
      let result: unknown;
      if (entry.needsHandle) {
        if (decodedArgs.length > 1) {
          throw new Error(
            `exposeBindingHandle supports a single argument, ${decodedArgs.length} received`
          );
        }
        const handle = new JSHandleImpl(this, decodedArgs[0]);
        result = await Promise.resolve(entry.callback(source, handle));
      } else {
        result = await Promise.resolve(entry.callback(source, ...decodedArgs));
      }
      if (result === undefined) {
        await ctrl
          .send(this.sessionId, 'resolve_exposed_binding', {
            call_id: payload.call_id,
            has_result: false,
          })
          .catch(() => undefined);
      } else {
        await ctrl.send(this.sessionId, 'resolve_exposed_binding', {
          call_id: payload.call_id,
          has_result: true,
          result,
        });
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      const stack = err instanceof Error ? err.stack : undefined;
      await ctrl
        .send(this.sessionId, 'resolve_exposed_binding', {
          call_id: payload.call_id,
          has_result: false,
          error: message,
          ...(stack ? { error_stack: stack } : {}),
        })
        .catch(() => undefined);
    }
  }

  async addScriptTag(options: AddScriptTagOptions): Promise<void> {
    if (
      !options ||
      (typeof options.url !== 'string' &&
        typeof options.path !== 'string' &&
        typeof options.content !== 'string')
    ) {
      throw new Error(
        'page.addScriptTag: Provide an object with a `url`, `path` or `content` property'
      );
    }

    if (typeof options.url === 'string') {
      const result = await this.evaluate<
        { ok: true } | { ok: false; error: string },
        { url: string; type?: string; id?: string }
      >(
        async ({ url, type, id }) => {
          const script = document.createElement('script');
          if (type) script.type = type;
          if (id) script.id = id;
          script.src = url;
          return await new Promise<{ ok: true } | { ok: false; error: string }>((resolve) => {
            script.addEventListener('load', () => resolve({ ok: true }), { once: true });
            script.addEventListener(
              'error',
              () => resolve({ ok: false, error: `Loading script from ${url} failed` }),
              { once: true }
            );
            (document.head || document.documentElement).appendChild(script);
          });
        },
        { url: options.url, type: options.type, id: options.id }
      );
      if (!result.ok) {
        throw new Error(`page.addScriptTag: ${result.error}`);
      }
      return;
    }

    let content = options.content ?? '';
    if (typeof options.path === 'string') {
      const absPath = path.resolve(options.path);
      const raw = await fs.readFile(absPath, 'utf8');
      content = `${raw}\n//# sourceURL=${options.path.replace(/\n/g, '')}`;
    }

    await this.evaluate<void, { content: string; type?: string; id?: string }>(
      async ({ content: code, type, id }) => {
        const script = document.createElement('script');
        if (type) script.type = type;
        if (id) script.id = id;
        script.text = code;
        (document.head || document.documentElement).appendChild(script);
        if (type === 'module') {
          await new Promise<void>((resolve) => setTimeout(resolve, 0));
        }
      },
      { content, type: options.type, id: options.id }
    );
  }

  async addStyleTag(options: AddStyleTagOptions): Promise<void> {
    if (
      !options ||
      (typeof options.url !== 'string' &&
        typeof options.path !== 'string' &&
        typeof options.content !== 'string')
    ) {
      throw new Error(
        'page.addStyleTag: Provide an object with a `url`, `path` or `content` property'
      );
    }

    if (typeof options.url === 'string') {
      const result = await this.evaluate<
        { ok: true } | { ok: false; error: string },
        { url: string }
      >(
        async ({ url }) => {
          const link = document.createElement('link');
          link.rel = 'stylesheet';
          link.href = url;
          return await new Promise<{ ok: true } | { ok: false; error: string }>((resolve) => {
            link.addEventListener('load', () => resolve({ ok: true }), { once: true });
            link.addEventListener(
              'error',
              () => resolve({ ok: false, error: `Loading style from ${url} failed` }),
              { once: true }
            );
            (document.head || document.documentElement).appendChild(link);
          });
        },
        { url: options.url }
      );
      if (!result.ok) {
        throw new Error(`page.addStyleTag: ${result.error}`);
      }
      return;
    }

    let content = options.content ?? '';
    if (typeof options.path === 'string') {
      const absPath = path.resolve(options.path);
      const raw = await fs.readFile(absPath, 'utf8');
      content = `${raw}\n/*# sourceURL=${options.path.replace(/\n/g, '')} */`;
    }

    const result = await this.evaluate<
      { ok: true } | { ok: false; error: string },
      { content: string }
    >(
      async ({ content: css }) => {
        const style = document.createElement('style');
        style.type = 'text/css';
        style.appendChild(document.createTextNode(css));
        return await new Promise<{ ok: true } | { ok: false; error: string }>((resolve) => {
          style.addEventListener('load', () => resolve({ ok: true }), { once: true });
          style.addEventListener(
            'error',
            () => resolve({ ok: false, error: 'Failed to load style tag' }),
            { once: true }
          );
          (document.head || document.documentElement).appendChild(style);
        });
      },
      { content }
    );
    if (!result.ok) {
      throw new Error(`page.addStyleTag: ${result.error}`);
    }
  }

  private isFatalPollError(err: unknown): boolean {
    if (isTestAbortedError(err) || this.closed) return true;
    const msg = err instanceof Error ? err.message : String(err);
    return (
      msg.includes('DaemonSocketClient is closed') ||
      msg.includes('SESSION_NOT_FOUND') ||
      msg.includes('Target closed') ||
      msg.includes('Session closed')
    );
  }

  async waitForURL(
    url: string | RegExp | ((url: URL) => boolean),
    options?: {
      timeout?: number;
      waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
    }
  ): Promise<void> {
    assertSupportedOptions('page.waitForURL', options);
    const waitUntil = options?.waitUntil ?? 'load';
    if (
      waitUntil !== 'load' &&
      waitUntil !== 'domcontentloaded' &&
      waitUntil !== 'networkidle' &&
      waitUntil !== 'commit'
    ) {
      throw new Error(
        `page.waitForURL: expected waitUntil to be one of "load", "domcontentloaded", "networkidle", "commit"; got ${JSON.stringify(waitUntil)}`
      );
    }
    const timeout = this.resolveNavTimeout(options?.timeout);
    const matcher =
      typeof url === 'function'
        ? (cur: string) => {
            try {
              return Boolean(url(new URL(cur)));
            } catch {
              return false;
            }
          }
        : url instanceof RegExp
          ? (() => {
              const re = new RegExp(url.source, url.flags.replace(/g/g, ''));
              return (cur: string) => re.test(cur);
            })()
          : (() => {
              const re = globToRegex(this.resolveUrl(url));
              return (cur: string) => re.test(cur);
            })();

    const start = Date.now();
    let lastUrl = this.currentUrl;
    while (true) {
      if (this.closed) {
        throw new Error('waitForURL: page was closed');
      }
      const remaining = Math.max(1, timeout - (Date.now() - start));
      try {
        const resp = await this.client.send(this.sessionId, 'locator_query', {
          query: { query: 'page_url' },
          timeout_ms: Math.min(5000, remaining),
        });
        const cur = String(resp.data?.payload ?? '');
        this.currentUrl = cur;
        lastUrl = cur;
        if (matcher(cur)) {
          if (waitUntil === 'commit') return;
          const loadRemaining = Math.max(1, timeout - (Date.now() - start));
          await this.waitForLoadState(waitUntil, { timeout: loadRemaining });
          const afterRemaining = Math.max(1, timeout - (Date.now() - start));
          const afterResp = await this.client.send(this.sessionId, 'locator_query', {
            query: { query: 'page_url' },
            timeout_ms: Math.min(5000, afterRemaining),
          });
          const afterUrl = String(afterResp.data?.payload ?? '');
          this.currentUrl = afterUrl;
          lastUrl = afterUrl;
          if (matcher(afterUrl)) return;
        }
      } catch (err) {
        if (isTestAbortedError(err) || this.isFatalPollError(err)) throw err;
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new TimeoutError(`waitForURL timed out after ${timeout}ms (last URL: ${lastUrl})`);
      }
      await abortableDelay(Math.min(30, left));
    }
  }

  async waitForNavigation(options?: {
    url?: string | RegExp | ((url: URL) => boolean);
    waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
    timeout?: number;
  }): Promise<Response | null> {
    const timeout = this.resolveNavTimeout(options?.timeout);
    const waitUntil = options?.waitUntil ?? 'load';
    const start = Date.now();
    const awaitLoadIfNeeded = async () => {
      if (waitUntil !== 'commit') {
        const remaining = Math.max(100, timeout - (Date.now() - start));
        await this.waitForLoadState(waitUntil, { timeout: remaining });
      }
    };
    if (options?.url !== undefined) {
      await this.waitForURL(options.url, { timeout, waitUntil });
      return null;
    }
    // Snapshot currentUrl synchronously before yielding so `Promise.all([page.waitForNavigation(), click()])`
    // does not race and capture the post-navigation URL as `startUrl`.
    let startUrl = this.currentUrl;
    if (!startUrl) {
      try {
        const initResp = await this.client.send(this.sessionId, 'locator_query', {
          query: { query: 'page_url' },
          timeout_ms: Math.min(5000, timeout),
        });
        if (initResp.data?.payload) {
          startUrl = String(initResp.data.payload);
          this.currentUrl = startUrl;
        }
      } catch (err) {
        if (this.isFatalPollError(err)) throw err;
      }
    }
    while (true) {
      if (this.closed) {
        throw new Error('waitForNavigation: page was closed');
      }
      const remaining = Math.max(1, timeout - (Date.now() - start));
      try {
        const resp = await this.client.send(this.sessionId, 'locator_query', {
          query: { query: 'page_url' },
          timeout_ms: Math.min(5000, remaining),
        });
        const cur = String(resp.data?.payload ?? '');
        this.currentUrl = cur;
        if (cur && cur !== startUrl) {
          await awaitLoadIfNeeded();
          return null;
        }
      } catch (err) {
        if (this.isFatalPollError(err)) throw err;
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new TimeoutError(`waitForNavigation timed out after ${timeout}ms`);
      }
      await abortableDelay(Math.min(30, left));
    }
  }

  async waitForTimeout(timeout: number): Promise<void> {
    await abortableDelay(timeout);
  }

  async pause(): Promise<void> {
    if (this.closed) return;
    const pwDebugRaw = process.env.PWDEBUG?.trim();
    const pwDebug = Boolean(
      pwDebugRaw && pwDebugRaw !== '0' && pwDebugRaw.toLowerCase() !== 'false'
    );
    const pauseFile = process.env.PLAYRIGHT_PAUSE_FILE?.trim() || '';
    const isHeaded = process.env.PLAYRIGHT_HEADED === '1';
    const hasTty = Boolean(process.stdin && process.stdin.isTTY);
    const isCi = Boolean(
      process.env.CI && process.env.CI !== '0' && process.env.CI.toLowerCase() !== 'false'
    );

    const shouldPause = pwDebug || Boolean(pauseFile) || (isHeaded && hasTty && !isCi);
    if (!shouldPause) {
      process.stderr.write(
        '[playright] page.pause() skipped in non-interactive headless mode (run with --debug or PWDEBUG=1 to pause)\n'
      );
      return;
    }

    const url = this.url();
    const hints: string[] = [];
    if (hasTty) hints.push('press ENTER in this terminal');
    if (isHeaded) hints.push('click "Resume" in the browser');
    if (pauseFile) hints.push(`create "${pauseFile}"`);
    const hintText = hints.length > 0 ? hints.join(', or ') : 'press Ctrl+C to abort';
    process.stderr.write(`[playright] Paused at ${url} — ${hintText} to resume.\n`);

    if (pauseFile && fsSync.existsSync(pauseFile)) {
      process.stderr.write('[playright] Resuming execution (resume signal file present).\n');
      return;
    }

    let bannerInjected = false;
    if (isHeaded || pwDebug) {
      try {
        bannerInjected = await this.evaluate<boolean>(
          `(() => {
            window.__playrightPauseResumed = false;
            const existing = document.getElementById('__playright_pause_banner__');
            if (existing) existing.remove();
            if (!document.body) return false;
            const bar = document.createElement('div');
            bar.id = '__playright_pause_banner__';
            bar.setAttribute(
              'style',
              'position:fixed;top:12px;right:12px;z-index:2147483647;display:flex;align-items:center;gap:10px;' +
              'padding:8px 12px;border-radius:999px;background:#0b1120;color:#f8fafc;' +
              'border:1px solid #10b981;box-shadow:0 8px 24px rgba(0,0,0,0.45);' +
              'font:600 12px/1 ui-sans-serif,-apple-system,BlinkMacSystemFont,sans-serif;'
            );
            const label = document.createElement('span');
            label.textContent = 'PlayRight Paused';
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.textContent = 'Resume';
            btn.setAttribute(
              'style',
              'cursor:pointer;border:none;border-radius:999px;padding:5px 12px;' +
              'background:#10b981;color:#042f2e;font:700 12px/1 ui-sans-serif,sans-serif;'
            );
            btn.addEventListener('click', () => {
              window.__playrightPauseResumed = true;
              bar.remove();
            });
            bar.appendChild(label);
            bar.appendChild(btn);
            document.body.appendChild(bar);
            return true;
          })()`
        );
      } catch {
        bannerInjected = false;
      }
    }

    if (!hasTty && !pauseFile && !bannerInjected) {
      process.stderr.write(
        '[playright] page.pause() skipped: no interactive resume channel available (no TTY, no PLAYRIGHT_PAUSE_FILE, and browser banner unavailable)\n'
      );
      return;
    }

    let fileTimer: ReturnType<typeof setInterval> | null = null;
    let bannerTimer: ReturnType<typeof setInterval> | null = null;
    let onStdinData: ((chunk: Buffer | string) => void) | null = null;
    let stdinResumed = false;

    const cleanup = () => {
      if (fileTimer) {
        clearInterval(fileTimer);
        fileTimer = null;
      }
      if (bannerTimer) {
        clearInterval(bannerTimer);
        bannerTimer = null;
      }
      if (onStdinData && process.stdin) {
        process.stdin.off('data', onStdinData);
        onStdinData = null;
      }
      if (stdinResumed && process.stdin) {
        process.stdin.pause();
        stdinResumed = false;
      }
    };

    try {
      await raceTestAbort(
        new Promise<void>((resolve) => {
          let done = false;
          const finish = () => {
            if (done) return;
            done = true;
            cleanup();
            resolve();
          };

          if (pauseFile) {
            fileTimer = setInterval(() => {
              if (this.closed || fsSync.existsSync(pauseFile)) {
                finish();
              }
            }, 50);
          }

          if (hasTty && process.stdin) {
            onStdinData = (chunk: Buffer | string) => {
              const s = typeof chunk === 'string' ? chunk : chunk.toString('utf8');
              if (s.includes('\n') || s.includes('\r')) {
                finish();
              }
            };
            process.stdin.on('data', onStdinData);
            process.stdin.resume();
            stdinResumed = true;
          }

          if (bannerInjected) {
            let checking = false;
            bannerTimer = setInterval(() => {
              if (done || checking) return;
              if (this.closed) {
                finish();
                return;
              }
              checking = true;
              this.evaluate<boolean>('Boolean(window.__playrightPauseResumed)')
                .then((resumed) => {
                  if (resumed) finish();
                })
                .catch(() => {
                  if (this.closed) finish();
                })
                .finally(() => {
                  checking = false;
                });
            }, 250);
          }
        })
      );
    } finally {
      cleanup();
      if (bannerInjected && !this.closed) {
        await this.evaluate(
          `(() => { const el = document.getElementById('__playright_pause_banner__'); if (el) el.remove(); })()`
        ).catch(() => undefined);
      }
      process.stderr.write('[playright] Resuming execution.\n');
    }
  }

  async waitForLoadState(state: LoadState = 'load', options?: TimeoutOption): Promise<void> {
    await this.waitDialogReady();
    await this.client.send(this.sessionId, 'wait_for_load_state', {
      state,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
    });
  }

  async emulateMedia(options: EmulateMediaOptions = {}): Promise<void> {
    assertSupportedOptions('page.emulateMedia', options);
    // `null` resets a dimension, an absent key leaves it as it is (Playwright semantics).
    const wire = (v: string | null | undefined) => (v === null ? 'null' : v);
    await this.client.send(this.sessionId, 'emulate_media', {
      media: wire(options.media),
      color_scheme: wire(options.colorScheme),
      reduced_motion: wire(options.reducedMotion),
      forced_colors: wire(options.forcedColors),
      contrast: wire(options.contrast),
    });
  }

  private resolveFrameForNetwork(frameId?: string | null, frameUrl?: string | null): Frame {
    if (frameId || frameUrl) {
      const all = this.frames();
      if (frameId) {
        const byId = all.find((f) => (f as { frameId?: string }).frameId === frameId);
        if (byId) return byId;
      }
      if (frameUrl) {
        const byUrl = all.find((f) => f.url() === frameUrl);
        if (byUrl) return byUrl;
      }
    }
    return this.mainFrame();
  }

  private rememberManagedRequest(
    requestId: string | undefined,
    req: ManagedRequest
  ): ManagedRequest {
    if (requestId) {
      if (!this.requestsById.has(requestId)) {
        if (this.requestsById.size >= 4000) {
          const oldest = this.requestsById.keys().next().value;
          if (oldest !== undefined) {
            this.requestsById.delete(oldest);
            this.requestNavEpochById.delete(oldest);
          }
        }
        this.requestsById.set(requestId, req);
        this.requestNavEpochById.set(requestId, this.navEpoch);
      }
    }
    if (!this.recordedRequests.includes(req)) {
      if (this.recordedRequests.length >= 1000) this.recordedRequests.shift();
      this.recordedRequests.push(req);
    }
    return req;
  }

  private getOrCreateNetworkRequest(
    reqUrl: string,
    kind: Record<string, unknown>,
    startedSeq?: number
  ): ManagedRequest {
    const requestId =
      typeof kind.request_id === 'string' && kind.request_id ? kind.request_id : undefined;
    const redirectedFromId =
      typeof kind.redirected_from_request_id === 'string' && kind.redirected_from_request_id
        ? kind.redirected_from_request_id
        : undefined;
    const frameId = typeof kind.frame_id === 'string' ? kind.frame_id : undefined;
    const frameUrl = typeof kind.frame_url === 'string' ? kind.frame_url : undefined;
    const existing = requestId ? this.requestsById.get(requestId) : undefined;
    if (existing) {
      existing._setRefreshHeaders(() =>
        this.pollTerminalNetworkHeaders({
          requestId,
          url: existing.url(),
          method: existing.method(),
          sinceSeq: startedSeq !== undefined ? Math.max(0, startedSeq - 1) : undefined,
          field: 'request_headers',
        })
      );
      existing._updateFromEvent(kind);
      if (redirectedFromId && !existing.redirectedFrom()) {
        const prev = this.requestsById.get(redirectedFromId) ?? null;
        if (prev) {
          existing._setRedirectedFrom(prev);
          prev._setRedirectedTo(existing);
        }
      }
      if (startedSeq !== undefined) {
        let responsePromise: Promise<Response | null> | null = null;
        existing._setResponseResolver(() => {
          responsePromise ??= this.waitForRequestOutcome(
            startedSeq,
            reqUrl,
            existing.method(),
            requestId
          );
          return responsePromise;
        });
      }
      return existing;
    }

    const method = String(kind.method ?? 'GET');
    const reqHeaders = headerRecord(kind.request_headers);
    const resourceType =
      typeof kind.resource_type === 'string' && kind.resource_type
        ? kind.resource_type.toLowerCase()
        : 'fetch';
    const prev = redirectedFromId ? (this.requestsById.get(redirectedFromId) ?? null) : null;
    let responsePromise: Promise<Response | null> | null = null;
    const req = makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => reqHeaders,
      postData: () => (typeof kind.post_data === 'string' ? kind.post_data : null),
      resourceType: () => resourceType,
      resolveFrame: () => this.resolveFrameForNetwork(frameId, frameUrl),
      refreshHeaders: () =>
        this.pollTerminalNetworkHeaders({
          requestId,
          url: reqUrl,
          method,
          sinceSeq: startedSeq !== undefined ? Math.max(0, startedSeq - 1) : undefined,
          field: 'request_headers',
        }),
      redirectedFrom: prev,
      response:
        startedSeq !== undefined
          ? () => {
              responsePromise ??= this.waitForRequestOutcome(startedSeq, reqUrl, method, requestId);
              return responsePromise;
            }
          : undefined,
      failure: () => null,
    });
    req._updateFromEvent(kind);
    if (prev) prev._setRedirectedTo(req);
    return this.rememberManagedRequest(requestId, req);
  }

  /** Request emitted at request-start; `.response()` waits for its matching response or failure. */
  private makeStartedRequest(
    reqUrl: string,
    startedSeq: number,
    kind: Record<string, unknown>
  ): ManagedRequest {
    return this.getOrCreateNetworkRequest(reqUrl, kind, startedSeq);
  }

  private async waitForRequestOutcome(
    startedSeq: number,
    reqUrl: string,
    method: string,
    requestId: string | undefined
  ): Promise<Response | null> {
    const rawTimeout = this.defaultTimeout;
    const deadline = rawTimeout === 0 ? Infinity : Date.now() + rawTimeout;
    let cursor = startedSeq;
    while (!this.closed && Date.now() < deadline) {
      const resp = await this.client.send(
        this.sessionId,
        'get_network',
        {
          errors_only: false,
          clear: false,
          limit: 200,
          since_seq: cursor,
          include_started: false,
        },
        { privileged: true }
      );
      const list = (resp.data?.payload ?? []) as Array<{
        seq?: number;
        kind: Record<string, unknown>;
      }>;
      for (const ev of list) {
        const seq = typeof ev.seq === 'number' ? ev.seq : 0;
        if (seq > cursor) cursor = seq;
        const k = ev.kind;
        const evReqId = typeof k.request_id === 'string' ? k.request_id : undefined;
        const idMatches =
          requestId !== undefined && evReqId !== undefined && evReqId === requestId;
        const urlMethodMatches =
          String(k.url ?? '') === reqUrl && String(k.method ?? 'GET') === method;
        if (!idMatches && !urlMethodMatches) continue;
        if (k.type === 'http_request' || k.type === 'http_failure') {
          return this.makeNetworkResponse(String(k.url ?? reqUrl), Number(k.status ?? 0), k);
        }
        if (k.type === 'request_failed') {
          return null;
        }
      }
      await this.waitForTimeout(30);
    }
    return null;
  }

  /** Response whose body is fetched from the browser on demand. */
  private makeNetworkResponse(reqUrl: string, status: number, kind: Record<string, unknown>): Response {
    const req = this.getOrCreateNetworkRequest(reqUrl, kind);
    const existingResp = req.existingResponse();
    if (existingResp && existingResp.status() === status && existingResp.url() === reqUrl) {
      return existingResp;
    }
    const frameId = typeof kind.frame_id === 'string' ? kind.frame_id : undefined;
    const frameUrl = typeof kind.frame_url === 'string' ? kind.frame_url : undefined;
    return buildNetworkResponse(
      this.client,
      this.sessionId,
      reqUrl,
      status,
      kind,
      req,
      () => this.resolveFrameForNetwork(frameId, frameUrl)
    );
  }

  private stripUrlHash(url: string): string {
    const idx = url.indexOf('#');
    return idx >= 0 ? url.slice(0, idx) : url;
  }

  /**
   * Waits briefly (bounded at `maxWaitMs`) for authoritative wire headers from the daemon
   * telemetry buffer: either a terminal event (`http_request`, `http_failure`, `request_failed`)
   * or, for `request_headers`, an in-place updated `request_started` with
   * `request_headers_complete === true` (so slow servers still expose `cookie` immediately).
   * Returns immediately on the first poll when the event is already buffered.
   */
  private async pollTerminalNetworkHeaders(opts: {
    requestId?: string;
    url: string;
    method: string;
    sinceSeq?: number;
    field: 'request_headers' | 'response_headers';
    maxWaitMs?: number;
  }): Promise<Record<string, string> | null> {
    if (this.closed) return null;
    const targetUrl = this.stripUrlHash(opts.url);
    const includeStarted = opts.field === 'request_headers';
    let targetRequestId = opts.requestId;
    const deadline = Date.now() + (opts.maxWaitMs ?? 500);
    let fallbackHeaders: Record<string, string> | null = null;
    while (!this.closed) {
      const filterByStartedSince = targetRequestId === undefined && opts.sinceSeq !== undefined;
      try {
        const resp = await this.client.send(
          this.sessionId,
          'get_network',
          {
            errors_only: false,
            clear: false,
            limit: 1000,
            include_started: includeStarted || filterByStartedSince,
            ...(opts.sinceSeq !== undefined ? { since_seq: opts.sinceSeq } : {}),
          },
          { privileged: true }
        );
        const list = (resp.data?.payload ?? []) as Array<{ kind?: Record<string, unknown> }>;
        let startedIdsSince: Set<string> | undefined;
        if (filterByStartedSince) {
          for (const entry of list) {
            const k = entry?.kind;
            if (k && String(k.type ?? '') === 'request_started' && typeof k.request_id === 'string' && k.request_id) {
              startedIdsSince ??= new Set();
              startedIdsSince.add(k.request_id);
            }
          }
        }
        for (let i = list.length - 1; i >= 0; i--) {
          const evKind = list[i]?.kind;
          if (!evKind) continue;
          const evType = String(evKind.type ?? '');
          const isTerminal =
            evType === 'http_request' ||
            evType === 'http_failure' ||
            evType === 'request_failed';
          const isCompleteStarted =
            includeStarted &&
            evType === 'request_started' &&
            evKind.request_headers_complete === true;
          if (!isTerminal && !isCompleteStarted) continue;
          const evRid =
            typeof evKind.request_id === 'string' && evKind.request_id
              ? evKind.request_id
              : undefined;
          if (targetRequestId !== undefined) {
            if (evRid !== targetRequestId) continue;
          } else {
            if (startedIdsSince && evRid && !startedIdsSince.has(evRid)) continue;
            const matchUrl =
              this.stripUrlHash(String(evKind.url ?? '')) === targetUrl &&
              String(evKind.method ?? 'GET') === opts.method;
            if (!matchUrl) continue;
          }
          const hdrs = headerRecord(evKind[opts.field]);
          if (
            opts.field === 'request_headers' &&
            (evType === 'http_request' || evType === 'http_failure') &&
            evKind.request_headers_complete === false
          ) {
            if (fallbackHeaders === null || Object.keys(hdrs).length > 0) {
              fallbackHeaders = hdrs;
            }
            if (targetRequestId === undefined && evRid !== undefined) {
              targetRequestId = evRid;
            }
            break;
          }
          return hdrs;
        }
      } catch {
        return fallbackHeaders;
      }
      if (Date.now() >= deadline) break;
      await abortableDelay(Math.min(15, Math.max(1, deadline - Date.now())));
    }
    return fallbackHeaders;
  }

  /**
   * Hydrates `requestsById` (including redirect chains and response headers) from daemon
   * network telemetry emitted since `sinceSeq`, so `goto()`/`reload()`/`goBack()`/`goForward()`
   * return a `Response` with synchronous `.headers()` and `.request().redirectedFrom()` even
   * when no `page.on('request'/'response')` listener was attached beforehand.
   */
  private async hydrateNavigationNetwork(
    sinceSeq: number,
    expectedNavEpoch: number
  ): Promise<void> {
    if (
      this.closed ||
      this.navEpoch !== expectedNavEpoch ||
      !/^https?:/i.test(this.currentUrl)
    ) {
      return;
    }
    const docUrlNoHash = this.stripUrlHash(this.currentUrl);
    const hasHydratedDoc = (): boolean => {
      for (const [rid, req] of this.requestsById.entries()) {
        if (this.requestNavEpochById.get(rid) !== expectedNavEpoch) continue;
        if (
          this.stripUrlHash(req.url()) === docUrlNoHash &&
          req.resourceType().toLowerCase() === 'document'
        ) {
          return req.existingResponse() !== null;
        }
      }
      return false;
    };
    if (hasHydratedDoc()) return;
    let cursor = sinceSeq;
    let seenDocTerminal = false;
    const deadline = Date.now() + 150;
    while (!this.closed && this.navEpoch === expectedNavEpoch) {
      try {
        const list = await this.readNetwork(this.client, cursor);
        if (this.closed || this.navEpoch !== expectedNavEpoch) return;
        for (const ev of list) {
          if (typeof ev.seq === 'number') {
            if (ev.seq <= cursor) continue;
            cursor = ev.seq;
          }
          const k = ev.kind;
          const reqUrl = String(k.url ?? '');
          const rt = typeof k.resource_type === 'string' ? k.resource_type : undefined;
          if (!reqUrl || this.isIgnoredNetworkUrl(reqUrl, rt)) continue;
          const rid =
            typeof k.request_id === 'string' && k.request_id ? k.request_id : undefined;
          const isDoc =
            (rt ?? '').toLowerCase() === 'document' ||
            (rid !== undefined &&
              this.requestsById.get(rid)?.resourceType().toLowerCase() === 'document');
          if (k.type === 'request_started') {
            this.makeStartedRequest(reqUrl, ev.seq, k);
            if (rid && !this.requestNavEpochById.has(rid)) {
              this.requestNavEpochById.set(rid, expectedNavEpoch);
            }
          } else if (k.type === 'http_request' || k.type === 'http_failure') {
            const status = Number(k.status ?? 0);
            const existing = rid ? this.requestsById.get(rid) : undefined;
            if (!existing || existing.existingResponse() === null) {
              this.makeNetworkResponse(reqUrl, status, k);
            }
            if (rid && !this.requestNavEpochById.has(rid)) {
              this.requestNavEpochById.set(rid, expectedNavEpoch);
            }
            const isRedirectHop =
              (status === 301 ||
                status === 302 ||
                status === 303 ||
                status === 307 ||
                status === 308) &&
              this.stripUrlHash(reqUrl) !== docUrlNoHash;
            if (isDoc && !isRedirectHop) {
              seenDocTerminal = true;
            }
          } else if (k.type === 'request_failed') {
            if (isDoc) {
              seenDocTerminal = true;
            }
          }
        }
      } catch {
        return;
      }
      if (seenDocTerminal || hasHydratedDoc() || Date.now() >= deadline) return;
      await abortableDelay(Math.min(15, Math.max(1, deadline - Date.now())));
    }
  }

  /** Response describing the main document after a navigation, or `null` for non-HTTP documents. */
  private makeDocumentResponse(
    reported: number | undefined,
    navSinceSeq?: number,
    expectedNavEpoch?: number
  ): Response | null {
    // Prefer the tracked document request from THIS navigation epoch so `goto().request()`
    // preserves `===` identity with `route.request()` and `waitForRequest()` without ever
    // binding to an older navigation's request or headers.
    const docUrl = this.currentUrl;
    const docUrlNoHash = this.stripUrlHash(docUrl);
    let existingReq: ManagedRequest | undefined;
    let existingReqId: string | undefined;
    for (const [rid, req] of this.requestsById.entries()) {
      if (
        expectedNavEpoch !== undefined &&
        this.requestNavEpochById.get(rid) !== expectedNavEpoch
      ) {
        continue;
      }
      if (
        this.stripUrlHash(req.url()) === docUrlNoHash &&
        req.resourceType().toLowerCase() === 'document'
      ) {
        existingReq = req;
        existingReqId = rid;
      }
    }
    return buildDocumentResponse(
      docUrl,
      reported,
      () => this.content(),
      () => this.evaluate(() => document.documentElement.innerText),
      () => this.mainFrame(),
      existingReq,
      () =>
        this.pollTerminalNetworkHeaders({
          requestId: existingReqId,
          url: docUrl,
          method: 'GET',
          sinceSeq: navSinceSeq,
          field: 'response_headers',
        }),
      () =>
        this.pollTerminalNetworkHeaders({
          requestId: existingReqId,
          url: docUrl,
          method: 'GET',
          sinceSeq: navSinceSeq,
          field: 'request_headers',
        })
    );
  }

  async waitForResponse(
    predicate: string | RegExp | ((res: Response) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Response> {
    assertSupportedOptions('page.waitForResponse', options);
    if (this.closed || Boolean(this.browserContext?.isClosed())) {
      throw new Error('Target page, context or browser has been closed');
    }
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitResponseSeq;
    const start = Date.now();
    while (
      !this.closed &&
      !this.browserContext?.isClosed() &&
      (timeout === 0 || Date.now() - start < timeout)
    ) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 1000,
        since_seq: startSeq,
        include_started: true,
      });
      const list =
        (resp.data?.payload as Array<{ seq?: number; kind: Record<string, unknown> }>) ?? [];
      for (let i = 0; i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === 'number' ? ev.seq : 0;
        if (seq <= startSeq || this.claimedResponseSeqs.has(seq)) continue;
        const k = ev.kind;
        const reqUrl = String(k.url ?? '');
        const rt = typeof k.resource_type === 'string' ? k.resource_type : undefined;
        if (!reqUrl || this.isIgnoredNetworkUrl(reqUrl, rt)) continue;
        if (k.type === 'request_started') {
          this.getOrCreateNetworkRequest(reqUrl, k, seq);
          continue;
        }
        if (k.type !== 'http_request' && k.type !== 'http_failure') continue;
        const status = Number(k.status);
        const resObj = this.makeNetworkResponse(reqUrl, status, k);
        const matched =
          typeof predicate === 'function'
            ? await predicate(resObj)
            : matchesUrlPattern(reqUrl, predicate);
        if (matched && !this.claimedResponseSeqs.has(seq)) {
          this.claimedResponseSeqs.add(seq);
          if (seq > this.lastWaitResponseSeq) {
            this.lastWaitResponseSeq = seq;
          }
          return resObj;
        }
      }
      await this.waitForTimeout(30);
    }
    if (this.closed || Boolean(this.browserContext?.isClosed())) {
      throw new Error('Target page, context or browser has been closed');
    }
    throw new TimeoutError(`waitForResponse timed out after ${timeout}ms`);
  }

  async waitForRequest(
    predicate: string | RegExp | ((req: Request) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Request> {
    assertSupportedOptions('page.waitForRequest', options);
    if (this.closed || Boolean(this.browserContext?.isClosed())) {
      throw new Error('Target page, context or browser has been closed');
    }
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitRequestSeq;
    const start = Date.now();
    while (
      !this.closed &&
      !this.browserContext?.isClosed() &&
      (timeout === 0 || Date.now() - start < timeout)
    ) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 1000,
        since_seq: startSeq,
        include_started: true,
      });
      const list =
        (resp.data?.payload as Array<{ seq?: number; kind: Record<string, unknown> }>) ?? [];
      for (let i = 0; i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === 'number' ? ev.seq : 0;
        if (seq <= startSeq || this.claimedRequestSeqs.has(seq)) continue;
        const k = ev.kind;
        if (k.type !== 'request_started') continue;
        const reqUrl = String(k.url ?? '');
        const rt = typeof k.resource_type === 'string' ? k.resource_type : undefined;
        if (!reqUrl || this.isIgnoredNetworkUrl(reqUrl, rt)) continue;
        const reqObj: Request = this.makeStartedRequest(reqUrl, seq, k);
        const matched =
          typeof predicate === 'function'
            ? await predicate(reqObj)
            : matchesUrlPattern(reqUrl, predicate);
        if (matched && !this.claimedRequestSeqs.has(seq)) {
          this.claimedRequestSeqs.add(seq);
          if (seq > this.lastWaitRequestSeq) {
            this.lastWaitRequestSeq = seq;
          }
          return reqObj;
        }
      }
      await this.waitForTimeout(30);
    }
    if (this.closed || Boolean(this.browserContext?.isClosed())) {
      throw new Error('Target page, context or browser has been closed');
    }
    throw new TimeoutError(`waitForRequest timed out after ${timeout}ms`);
  }

  async flushNetworkNow(): Promise<void> {
    if (this.networkFeed.active && !this.closed) {
      await this.flushNetwork();
    }
  }

  async flushHarRecorders(): Promise<void> {
    if (this.harRecorders.length === 0) return;
    const recorders = this.harRecorders.splice(0);
    for (const recorder of recorders) {
      await recorder.flush();
    }
  }

  async route(
    url: UrlMatcher,
    handler: (route: Route, request: Request) => Promise<void> | void,
    options?: { times?: number }
  ): Promise<void> {
    assertSupportedOptions('page.route', options);
    const times = options?.times;
    if (times !== undefined && (!Number.isInteger(times) || times < 0)) {
      throw new Error(`page.route: options.times must be a non-negative integer, got ${String(times)}`);
    }
    if (times === 0) return;
    const entry: RouteEntry = {
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler,
      remainingTimes: times,
      onExhausted: () => {
        const idx = this.routes.indexOf(entry);
        if (idx >= 0) {
          this.routes.splice(idx, 1);
        }
      },
      onExhaustedAfter: () => {
        return this.syncFetchPatterns().catch(() => undefined);
      },
    };
    this.routes.push(entry);
    await this.syncFetchPatterns();
  }

  async routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void> {
    assertSupportedOptions('page.routeFromHAR', options);
    const pattern = options?.url ?? '**/*';
    const { HarRecorder, HarRouter } = await import('./har.ts');
    if (options?.update) {
      const recorder = HarRecorder.fromRouteUpdateOptions(
        har,
        options,
        this.browserContext?.engineName
      );
      this.harRecorders.push(recorder);
      await this.route(pattern, (route, request) => recorder.handleUpdateRoute(route, request));
      return;
    }
    const router = await HarRouter.create(har, options);
    await this.route(pattern, (route, request) => router.handleRoute(route, request));
  }

  private getOrCreateWsRouteManager(): Promise<WsRouteManager> {
    if (this.wsRouteManager) return Promise.resolve(this.wsRouteManager);
    if (!this.wsRouteManagerPromise) {
      this.wsRouteManagerPromise = import('./ws_route.ts')
        .then(({ WsRouteManager }) => {
          const manager = new WsRouteManager(
            () => this.browserContext?.wsRouteEntries() ?? [],
            matchesUrlPattern
          );
          this.wsRouteManager = manager;
          return manager;
        })
        .catch((err) => {
          this.wsRouteManagerPromise = null;
          throw err;
        });
    }
    return this.wsRouteManagerPromise;
  }

  private ensureWsRouteInitScript(): Promise<void> {
    if (this.wsRouteInitScriptAdded) return Promise.resolve();
    if (!this.wsRouteInitScriptPromise) {
      this.wsRouteInitScriptPromise = (async () => {
        const { WS_ROUTE_INIT_SCRIPT } = await import('./ws_route.ts');
        await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
        this.wsRouteInitScriptAdded = true;
      })().catch((err) => {
        this.wsRouteInitScriptPromise = null;
        throw err;
      });
    }
    return this.wsRouteInitScriptPromise;
  }

  async ensureWsRouteInstalled(skipInitScript = false): Promise<void> {
    if (this.wsRouteInstalled) {
      if (!skipInitScript && !this.wsRouteInitScriptAdded) {
        await this.ensureWsRouteInitScript();
      }
      return;
    }
    if (!this.wsRouteInstallPromise) {
      this.wsRouteInstallPromise = (async () => {
        const { WS_ROUTE_BINDING_NAME, WS_ROUTE_INIT_SCRIPT } = await import('./ws_route.ts');
        const manager = await this.getOrCreateWsRouteManager();
        if (!this.hasExposedBinding(WS_ROUTE_BINDING_NAME)) {
          await this.registerExposedBinding(
            WS_ROUTE_BINDING_NAME,
            (_source, action: string, payload: Record<string, unknown>) =>
              manager.handleBridgeCall(action, payload ?? {}),
            false,
            false
          );
        }
        if (!skipInitScript) {
          await this.ensureWsRouteInitScript();
        }
        await this.evaluate(WS_ROUTE_INIT_SCRIPT).catch(() => undefined);
        this.wsRouteInstalled = true;
      })().catch((err) => {
        this.wsRouteInstallPromise = null;
        throw err;
      });
    }
    await this.wsRouteInstallPromise;
    if (!skipInitScript && !this.wsRouteInitScriptAdded) {
      await this.ensureWsRouteInitScript();
    }
  }

  async routeWebSocket(
    url: UrlMatcher,
    handler: (ws: WebSocketRoute) => Promise<void> | void
  ): Promise<void> {
    if (typeof handler !== 'function') {
      throw new Error('page.routeWebSocket: handler must be a function');
    }
    const manager = await this.getOrCreateWsRouteManager();
    manager.addPageRoute({ matcher: url, handler });
    await this.ensureWsRouteInstalled(false);
  }

  async unroute(
    url: UrlMatcher,
    handler?: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void> {
    this.routes = this.routes.filter(
      (r) => !sameUrlMatcher(r.matcher, url) || (handler !== undefined && r.handler !== handler)
    );
    await this.syncFetchPatterns();
  }

  async unrouteAll(): Promise<void> {
    this.routes = [];
    await this.syncFetchPatterns();
  }

  private handlerChain(url: string): RouteEntry[] {
    const contextRoutes = this.browserContext ? this.browserContext.routeEntries() : [];
    return [...this.routes].reverse().concat([...contextRoutes].reverse())
      .filter((r) => matchesUrlPattern(url, r.matcher));
  }

  /** Re-sends the interception patterns (page and context routes) to the daemon. */
  async syncFetchPatterns(): Promise<void> {
    const contextRoutes = this.browserContext ? this.browserContext.routeEntries() : [];
    const all = [...this.routes, ...contextRoutes];
    if (all.length === 0 && !this.routeClient) return;
    if (!this.routeClient) {
      this.routeClient = new DaemonSocketClient(this.socketPath);
    }
    const patterns = Array.from(new Set(all.map((r) => r.cdpPattern)));
    this.routeControlClient ??= new DaemonSocketClient(this.socketPath);
    await this.routeControlClient.send(this.sessionId, 'set_network_routes', { patterns });

    if (patterns.length > 0 && !this.routeLoopActive) {
      this.routeLoopActive = true;
      void this.runRouteLoop();
    } else if (patterns.length === 0) {
      this.routeLoopActive = false;
    }
  }

  private async runRouteLoop(): Promise<void> {
    const routeClient = this.routeClient;
    while (this.routeLoopActive && routeClient && this.routeClient === routeClient) {
      try {
        const resp = await routeClient.send(this.sessionId, 'poll_route_intercept', {
          timeout_ms: 200,
        });
        const payload = resp.data?.payload as InterceptPayload | null | undefined;
        if (!payload) continue;

        dispatchRouteIntercept(
          {
            routeClient,
            socketPath: this.socketPath,
            sessionId: this.sessionId,
            browserContext: this.browserContext,
            handlerChain: (url) => this.handlerChain(url),
            resolveFrame: (fid, furl) => this.resolveFrameForNetwork(fid, furl),
            resolveRequest: (p, fallback) => {
              const rid = typeof p.request_id === 'string' && p.request_id ? p.request_id : undefined;
              if (rid) {
                const existing = this.requestsById.get(rid);
                if (existing) return existing;
              }
              const req = fallback();
              req._setRefreshHeaders(() =>
                this.pollTerminalNetworkHeaders({
                  requestId: rid,
                  url: req.url(),
                  method: req.method(),
                  field: 'request_headers',
                })
              );
              return this.rememberManagedRequest(rid, req);
            },
          },
          payload
        );
      } catch {
        break;
      }
    }
  }

  private readonly activeWaitForEventCancelers = new Set<{
    event: string;
    cancel: (err: Error) => void;
    inFlight?: () => boolean;
  }>();
  private ownedByNewPageClose: (() => Promise<void>) | null = null;

  /**
   * Internal: marks a page created via `browser.newPage()` so `page.close()` closes its
   * implicit owning `BrowserContext` (matching Playwright's `browser.newPage()` contract).
   */
  setOwnedByNewPageClose(fn: () => Promise<void>): void {
    this.ownedByNewPageClose = fn;
  }

  private cancelWaitForEventWaiters(includeClose: boolean): void {
    if (this.activeWaitForEventCancelers.size === 0) return;
    const closedErr = new Error('Target page, context or browser has been closed');
    for (const entry of [...this.activeWaitForEventCancelers]) {
      if (!includeClose && entry.event === 'close') continue;
      if (includeClose && entry.event === 'close' && entry.inFlight?.()) continue;
      this.activeWaitForEventCancelers.delete(entry);
      entry.cancel(closedErr);
    }
  }

  private raceWithTimeout<T>(promise: Promise<T>, ms: number, fallback: T): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | null = null;
    const timeoutPromise = new Promise<T>((resolve) => {
      timer = setTimeout(() => resolve(fallback), ms);
    });
    return Promise.race([promise, timeoutPromise]).finally(() => {
      if (timer) clearTimeout(timer);
    });
  }

  async cleanup(): Promise<void> {
    onPageUrl(this.sessionId, null);
    this.client.setSessionSlowMo(this.sessionId, undefined);
    this.routeLoopActive = false;
    this.dialogLoopActive = false;
    this.popupLoopActive = false;
    this.dialogEnablePromise = null;
    this.dialogWaiters = [];
    this.fileChooserLoopActive = false;
    this.fileChooserEnablePromise = null;
    this.fileChooserWaiters = [];
    this.popupWaiters = [];
    this.cancelWaitForEventWaiters(false);
    this.locatorHandlers = [];
    this.activeLocatorHandlerEntry = null;
    const rc = this.routeClient;
    this.routeClient = null;
    const rcc = this.routeControlClient;
    this.routeControlClient = null;
    if (rcc) {
      try {
        await this.raceWithTimeout(
          rcc
            .send(this.sessionId, 'set_network_routes', { patterns: [] }, { privileged: true })
            .then(() => undefined),
          500,
          undefined
        );
      } catch {
        // Ignore cleanup failure when session is ending
      } finally {
        rcc.close();
      }
    }
    rc?.close();
    const dc = this.dialogControlClient;
    this.dialogControlClient = null;
    if (dc) {
      try {
        await this.raceWithTimeout(
          dc
            .send(this.sessionId, 'set_dialog_interception', { enabled: false })
            .then(() => undefined),
          500,
          undefined
        );
      } catch {
        // Ignore cleanup failure when session is ending
      } finally {
        dc.close();
      }
    }
    const dp = this.dialogPollClient;
    this.dialogPollClient = null;
    dp?.close();
    const fcc = this.fileChooserControlClient;
    this.fileChooserControlClient = null;
    if (fcc) {
      try {
        await this.raceWithTimeout(
          fcc
            .send(this.sessionId, 'set_file_chooser_interception', { enabled: false })
            .then(() => undefined),
          500,
          undefined
        );
      } catch {
        // Ignore cleanup failure when session is ending
      } finally {
        fcc.close();
      }
    }
    const fcp = this.fileChooserPollClient;
    this.fileChooserPollClient = null;
    fcp?.close();
    this.wsRouteManager?.dispose();
    this.wsRouteManager = null;
    this.wsRouteManagerPromise = null;
    this.wsRouteInstalled = false;
    this.wsRouteInstallPromise = null;
    this.wsRouteInitScriptAdded = false;
    this.wsRouteInitScriptPromise = null;
    this.stopBindingLoop();
    this.stopWorkerFeed();
    for (const w of this.knownWorkers.values()) {
      w.markClosed();
    }
    this.knownWorkers.clear();
    this.stopConsoleFeed();
    this.stopNetworkFeed();
    this.stopFrameFeed();
    this.stopDownloadFeed();
    const pc = this.popupClient;
    this.popupClient = null;
    pc?.close();
    await this.finalizeVideo();
    if (this.ownsClient) {
      this.client.close();
    }
  }

  video(): Video | null {
    return this.videoImpl;
  }

  videoHandle(): VideoImpl | null {
    return this.videoImpl;
  }

  async finalizeVideo(): Promise<void> {
    if (!this.videoImpl) return;
    if (this.videoStopPromise) {
      await this.videoStopPromise;
      return;
    }
    const video = this.videoImpl;
    this.videoStopPromise = (async () => {
      if (video.isFinalized()) return;
      const stopClient = new DaemonSocketClient(this.socketPath);
      try {
        const resp = await this.raceWithTimeout(
          stopClient.send(this.sessionId, 'stop_video', undefined, { privileged: true }),
          15_000,
          null
        );
        const payload = resp?.data?.payload as { path?: string } | null | undefined;
        if (payload && typeof payload.path === 'string' && payload.path.length > 0) {
          video.markFinalized(payload.path);
          return;
        }
        if (fsSync.existsSync(video.targetPath)) {
          video.markFinalized(video.targetPath);
        } else {
          video.markFailed(new Error(`Video recording timed out before finalizing ${video.targetPath}`));
        }
      } catch (err) {
        if (fsSync.existsSync(video.targetPath)) {
          video.markFinalized(video.targetPath);
        } else {
          video.markFailed(err instanceof Error ? err : new Error(String(err)));
        }
      } finally {
        stopClient.close();
      }
    })();
    await this.videoStopPromise;
  }

  markClosed(): void {
    if (this.closed) return;
    this.closed = true;
    onPageUrl(this.sessionId, null);
    this.stopFileChooserLoop();
    this.wsRouteManager?.dispose();
    this.wsRouteManager = null;
    this.wsRouteManagerPromise = null;
    this.wsRouteInstalled = false;
    this.wsRouteInstallPromise = null;
    this.wsRouteInitScriptAdded = false;
    this.wsRouteInitScriptPromise = null;
    this.stopBindingLoop();
    this.stopWorkerFeed();
    for (const w of this.knownWorkers.values()) {
      w.markClosed();
    }
    this.knownWorkers.clear();
    this.stopConsoleFeed();
    this.stopNetworkFeed();
    this.stopFrameFeed();
    this.stopDownloadFeed();
    this.ownedByNewPageClose = null;
    this.browserContext?.unregisterPage(this);
    this.cancelWaitForEventWaiters(false);
    this.emit('close', this);
    this.cancelWaitForEventWaiters(true);
  }

  async close(): Promise<void> {
    if (this.closed) return;
    if (this.ownedByNewPageClose) {
      const closeOwner = this.ownedByNewPageClose;
      this.ownedByNewPageClose = null;
      await closeOwner();
      return;
    }
    await this.flushNetworkNow().catch(() => undefined);
    await this.flushHarRecorders();
    this.closed = true;
    onPageUrl(this.sessionId, null);
    this.browserContext?.unregisterPage(this);
    await this.cleanup();
    if (this.closeSessionOnClose) {
      const closeClient = new DaemonSocketClient(this.socketPath);
      try {
        await this.raceWithTimeout(
          closeClient
            .send('default', 'close_session', {
              target_session: this.sessionId,
              all: false,
            })
            .then(() => undefined),
          500,
          undefined
        );
      } catch {
        // Best-effort close of tab session
      } finally {
        closeClient.close();
      }
    }
    this.emit('close', this);
    this.cancelWaitForEventWaiters(true);
  }

  async screenshot(options?: ScreenshotOptions): Promise<Uint8Array> {
    assertSupportedOptions('page.screenshot', options);
    const query = buildScreenshotQuery(options);
    const resp = await this.client.send(this.sessionId, 'locator_query', {
      query,
      ...(options?.timeout !== undefined ? { timeout_ms: options.timeout } : {}),
    });
    const res = resp.data?.payload as { base64: string };
    const bytes = Buffer.from(res.base64, 'base64');
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, bytes);
    }
    return bytes;
  }

  /** Internal: captures a JPEG screenshot for tracing without triggering API call instrumentation. */
  async captureTraceScreenshot(): Promise<Buffer | null> {
    if (this.closed) return null;
    try {
      const query = buildScreenshotQuery({ type: 'jpeg', quality: 60 });
      query.trace_frame = true;
      const resp = await this.client.send(this.sessionId, 'locator_query', {
        query,
        timeout_ms: 2000,
      });
      const res = resp.data?.payload as { base64?: string } | undefined;
      return res?.base64 ? Buffer.from(res.base64, 'base64') : null;
    } catch {
      return null;
    }
  }

  /** Internal: captures document HTML for tracing without triggering API call instrumentation. */
  async captureTraceHtml(): Promise<string | null> {
    if (this.closed) return null;
    try {
      const resp = await this.client.send(this.sessionId, 'locator_query', {
        query: { query: 'page_content' },
        timeout_ms: 2000,
      });
      return typeof resp.data?.payload === 'string'
        ? resp.data.payload
        : String(resp.data?.payload ?? '');
    } catch {
      return null;
    }
  }

  /** Internal: flushes pending network and console telemetry for tracing. */
  async flushTelemetryForTrace(): Promise<void> {
    if (this.closed) return;
    await this.flushNetworkNow().catch(() => undefined);
    if (this.consoleFeed.active) {
      await this.flushConsole().catch(() => undefined);
    }
  }

  async pdf(options?: PdfOptions): Promise<BinaryBuffer> {
    const dim = (v: string | number | undefined): string | undefined =>
      v === undefined ? undefined : typeof v === 'number' ? `${v}px` : v;
    const args: Record<string, unknown> = {};
    if (options) {
      if (options.scale !== undefined) args.scale = options.scale;
      if (options.displayHeaderFooter !== undefined) {
        args.display_header_footer = options.displayHeaderFooter;
      }
      if (options.headerTemplate !== undefined) args.header_template = options.headerTemplate;
      if (options.footerTemplate !== undefined) args.footer_template = options.footerTemplate;
      if (options.printBackground !== undefined) args.print_background = options.printBackground;
      if (options.landscape !== undefined) args.landscape = options.landscape;
      if (options.pageRanges !== undefined) args.page_ranges = options.pageRanges;
      if (options.format !== undefined) args.format = options.format;
      if (options.width !== undefined) args.width = dim(options.width);
      if (options.height !== undefined) args.height = dim(options.height);
      if (options.margin !== undefined) {
        args.margin = {
          ...(options.margin.top !== undefined ? { top: dim(options.margin.top) } : {}),
          ...(options.margin.right !== undefined ? { right: dim(options.margin.right) } : {}),
          ...(options.margin.bottom !== undefined ? { bottom: dim(options.margin.bottom) } : {}),
          ...(options.margin.left !== undefined ? { left: dim(options.margin.left) } : {}),
        };
      }
      if (options.preferCSSPageSize !== undefined) {
        args.prefer_css_page_size = options.preferCSSPageSize;
      }
      if (options.outline !== undefined) args.outline = options.outline;
      if (options.tagged !== undefined) args.tagged = options.tagged;
    }
    const resp = await this.client.send(this.sessionId, 'page_pdf', args);
    const res = resp.data?.payload as { base64: string };
    const buf = Buffer.from(res.base64, 'base64');
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, buf);
    }
    return buf;
  }

  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  on(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  on(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  on(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  on(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  on(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  on(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: string, listener: (...args: unknown[]) => void): void;
  on(event: string, listener: (...args: any[]) => unknown): void {
    this.emitter.addEventListener(event, listener, false);
    if (event === 'dialog') {
      void this.ensureDialogLoop();
    } else if (event === 'filechooser') {
      void this.ensureFileChooserLoop();
    } else if (event === 'worker') {
      this.ensureWorkerFeed();
    } else if (event === 'popup') {
      this.ensurePopupLoop();
    } else if (event === 'console' || event === 'pageerror') {
      this.ensureConsoleFeed();
    } else if (
      event === 'request' ||
      event === 'response' ||
      event === 'requestfinished' ||
      event === 'requestfailed'
    ) {
      this.ensureNetworkFeed();
    } else if (
      event === 'frameattached' ||
      event === 'framenavigated' ||
      event === 'framedetached'
    ) {
      this.ensureFrameFeed();
    } else if (event === 'download') {
      this.ensureDownloadFeed();
    }
  }

  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  once(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  once(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  once(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  once(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  once(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  once(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: string, listener: (...args: unknown[]) => void): void;
  once(event: string, listener: (...args: any[]) => unknown): void {
    this.emitter.addEventListener(event, listener, true);
    if (event === 'dialog') {
      void this.ensureDialogLoop();
    } else if (event === 'filechooser') {
      void this.ensureFileChooserLoop();
    } else if (event === 'worker') {
      this.ensureWorkerFeed();
    } else if (event === 'popup') {
      this.ensurePopupLoop();
    } else if (event === 'console' || event === 'pageerror') {
      this.ensureConsoleFeed();
    } else if (
      event === 'request' ||
      event === 'response' ||
      event === 'requestfinished' ||
      event === 'requestfailed'
    ) {
      this.ensureNetworkFeed();
    } else if (
      event === 'frameattached' ||
      event === 'framenavigated' ||
      event === 'framedetached'
    ) {
      this.ensureFrameFeed();
    } else if (event === 'download') {
      this.ensureDownloadFeed();
    }
  }

  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  off(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  off(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  off(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  off(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  off(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  off(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: string, listener: (...args: unknown[]) => void): void;
  off(event: string, listener: (...args: any[]) => unknown): void {
    this.emitter.removeEventListener(event, listener);
    if ((event === 'console' || event === 'pageerror') && !this.hasConsoleListeners()) {
      this.stopConsoleFeed();
    }
    if (
      (event === 'request' ||
        event === 'response' ||
        event === 'requestfinished' ||
        event === 'requestfailed') &&
      !this.hasNetworkListeners()
    ) {
      this.stopNetworkFeed();
    }
    if (
      (event === 'frameattached' ||
        event === 'framenavigated' ||
        event === 'framedetached') &&
      !this.hasFrameListeners()
    ) {
      this.stopFrameFeed();
    }
    if (event === 'download' && !this.hasDownloadConsumers()) {
      this.stopDownloadFeed();
    }
    if (event === 'worker' && !this.hasWorkerListeners()) {
      this.stopWorkerFeed();
    }
    if (event === 'filechooser' && !this.hasFileChooserConsumers()) {
      this.stopFileChooserLoop();
    }
    if (event === 'dialog' && !this.hasDialogConsumers()) {
      this.dialogLoopActive = false;
      this.dialogEnablePromise = null;
      const dp = this.dialogPollClient;
      this.dialogPollClient = null;
      dp?.close();
      if (this.dialogControlClient) {
        void this.dialogControlClient
          .send(this.sessionId, 'set_dialog_interception', { enabled: false })
          .catch(() => undefined);
      }
    } else if (event === 'popup' && !this.hasPopupConsumers()) {
      this.popupLoopActive = false;
      const pc = this.popupClient;
      this.popupClient = null;
      pc?.close();
    }
  }

  addListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  addListener(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  addListener(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  addListener(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  addListener(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  addListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  addListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  addListener(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  addListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: string, listener: (...args: unknown[]) => void): void;
  addListener(event: string, listener: (...args: any[]) => unknown): void {
    this.on(event, listener);
  }

  removeListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  removeListener(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  removeListener(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  removeListener(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  removeListener(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  removeListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  removeListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  removeListener(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  removeListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: string, listener: (...args: unknown[]) => void): void;
  removeListener(event: string, listener: (...args: any[]) => unknown): void {
    this.off(event, listener);
  }

  removeAllListeners(event?: string): void {
    const events = event !== undefined ? [event] : this.emitter.eventNames();
    for (const ev of events) {
      for (const fn of this.emitter.listenersFor(ev)) {
        this.off(ev, fn);
      }
      this.emitter.removeAllEventListeners(ev);
    }
  }

  listenerCount(event: string): number {
    return this.emitter.listenerCount(event);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  prependListener(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.prependEventListener(event, listener, false);
    if (event === 'console' || event === 'pageerror') this.ensureConsoleFeed(false);
    else if (
      event === 'request' ||
      event === 'response' ||
      event === 'requestfinished' ||
      event === 'requestfailed'
    ) {
      this.ensureNetworkFeed(false);
    } else if (event === 'download') this.downloadFeed.ensure();
    else if (event === 'worker') this.ensureWorkerFeed();
    else if (event === 'frameattached' || event === 'framenavigated' || event === 'framedetached') {
      this.ensureFrameFeed();
    } else if (event === 'dialog') void this.ensureDialogLoop();
    else if (event === 'filechooser') void this.ensureFileChooserLoop();
    else if (event === 'popup') this.ensurePopupLoop();
    return this;
  }

  async consoleMessages(): Promise<ConsoleMessage[]> {
    if (!this.closed) {
      await this.deliverConsole(this.client).catch(() => undefined);
    }
    return [...this.recordedConsoleMessages];
  }

  async pageErrors(): Promise<Error[]> {
    if (!this.closed) {
      await this.deliverConsole(this.client).catch(() => undefined);
    }
    return [...this.recordedPageErrors];
  }

  async requests(): Promise<Request[]> {
    if (!this.closed) {
      await this.deliverNetwork(this.client).catch(() => undefined);
    }
    return [...this.recordedRequests];
  }

  async requestGC(): Promise<void> {
    if (this.closed) return;
    if (this.browserContext.engineName === 'chromium') {
      try {
        const cdp = await this.browserContext.newCDPSession(this);
        try {
          await cdp.send('HeapProfiler.collectGarbage');
        } finally {
          await cdp.detach().catch(() => undefined);
        }
      } catch {
        // Best-effort GC trigger.
      }
    }
  }

  readonly coverage = {
    startJSCoverage: async (): Promise<void> => {
      throw new Error(
        'UnsupportedByEngine: page.coverage.startJSCoverage() is not implemented in PlayRight yet'
      );
    },
    stopJSCoverage: async (): Promise<unknown[]> => {
      throw new Error(
        'UnsupportedByEngine: page.coverage.stopJSCoverage() is not implemented in PlayRight yet'
      );
    },
    startCSSCoverage: async (): Promise<void> => {
      throw new Error(
        'UnsupportedByEngine: page.coverage.startCSSCoverage() is not implemented in PlayRight yet'
      );
    },
    stopCSSCoverage: async (): Promise<unknown[]> => {
      throw new Error(
        'UnsupportedByEngine: page.coverage.stopCSSCoverage() is not implemented in PlayRight yet'
      );
    },
  };

  waitForEvent(event: 'popup', options?: TimeoutOption): Promise<Page>;
  waitForEvent(event: 'download', options?: TimeoutOption): Promise<Download>;
  waitForEvent(event: 'dialog', options?: TimeoutOption): Promise<Dialog>;
  waitForEvent(
    event: 'filechooser',
    optionsOrPredicate?: WaitForEventOptions<FileChooser>
  ): Promise<FileChooser>;
  waitForEvent(
    event: 'worker',
    optionsOrPredicate?: WaitForEventOptions<Worker>
  ): Promise<Worker>;
  waitForEvent(event: 'request', options?: TimeoutOption): Promise<Request>;
  waitForEvent(event: 'response', options?: TimeoutOption): Promise<Response>;
  waitForEvent(event: 'requestfinished', options?: TimeoutOption): Promise<Request>;
  waitForEvent(event: 'requestfailed', options?: TimeoutOption): Promise<Request>;
  waitForEvent(
    event: 'frameattached',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(
    event: 'framenavigated',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(
    event: 'framedetached',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(event: string, options?: TimeoutOption): Promise<unknown>;
  async waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<any>): Promise<any> {
    const predicate =
      typeof optionsOrPredicate === 'function'
        ? optionsOrPredicate
        : optionsOrPredicate?.predicate;
    const alreadyClosed = this.closed || Boolean(this.browserContext?.isClosed());
    if (alreadyClosed) {
      if (event !== 'close') {
        throw new Error('Target page, context or browser has been closed');
      }
      if (!predicate) {
        return this;
      }
      const matched = await Promise.resolve(predicate(this));
      if (matched) {
        return this;
      }
      throw new Error('Target page, context or browser has been closed');
    }
    const rawTimeout =
      typeof optionsOrPredicate === 'function' ? undefined : optionsOrPredicate?.timeout;
    const timeout = this.resolveActionTimeout(rawTimeout);
    if (event === 'filechooser') {
      return await raceTestAbort(
        new Promise<FileChooser>((resolve, reject) => {
          let settled = false;
          let entry: { event: string; cancel: (err: Error) => void } | null = null;
          const finish = (fc: FileChooser) => {
            if (settled) return;
            settled = true;
            if (timer) clearTimeout(timer);
            if (entry) this.activeWaitForEventCancelers.delete(entry);
            this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
            resolve(fc);
          };
          const fail = (err: unknown) => {
            if (settled) return;
            settled = true;
            if (timer) clearTimeout(timer);
            if (entry) this.activeWaitForEventCancelers.delete(entry);
            this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
            reject(err);
          };
          const timer =
            timeout === 0
              ? null
              : setTimeout(() => {
                  fail(new TimeoutError(`waitForEvent('filechooser') timed out after ${timeout}ms`));
                }, timeout);
          entry = { event: 'filechooser', cancel: fail };
          this.activeWaitForEventCancelers.add(entry);
          const waiter = async (fc: FileChooser) => {
            if (settled) return;
            if (!predicate) {
              finish(fc);
              return;
            }
            try {
              const matched = await Promise.resolve(predicate(fc));
              if (matched) finish(fc);
            } catch (err) {
              fail(err);
            }
          };
          this.fileChooserWaiters.push(waiter);
          void this.ensureFileChooserLoop();
        })
      );
    }
    if (event === 'dialog') {
      await this.ensureDialogLoop();
      return await raceTestAbort(new Promise<Dialog>((resolve, reject) => {
        let settled = false;
        let entry: { event: string; cancel: (err: Error) => void } | null = null;
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (entry) this.activeWaitForEventCancelers.delete(entry);
          this.dialogWaiters = this.dialogWaiters.filter((w) => w !== waiter);
          reject(err);
        };
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                fail(new TimeoutError(`waitForEvent('dialog') timed out after ${timeout}ms`));
              }, timeout);
        entry = { event: 'dialog', cancel: fail };
        this.activeWaitForEventCancelers.add(entry);
        const waiter = (dialog: Dialog) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (entry) this.activeWaitForEventCancelers.delete(entry);
          resolve(dialog);
        };
        this.dialogWaiters.push(waiter);
      }));
    }

    if (event === 'popup') {
      this.ensurePopupLoop();
      return await raceTestAbort(new Promise<Page>((resolve, reject) => {
        let settled = false;
        let entry: { event: string; cancel: (err: Error) => void } | null = null;
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (entry) this.activeWaitForEventCancelers.delete(entry);
          this.popupWaiters = this.popupWaiters.filter((w) => w !== waiter);
          reject(err);
        };
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                fail(new TimeoutError(`waitForEvent('popup') timed out after ${timeout}ms`));
              }, timeout);
        entry = { event: 'popup', cancel: fail };
        this.activeWaitForEventCancelers.add(entry);
        const waiter = (popupPage: Page) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (entry) this.activeWaitForEventCancelers.delete(entry);
          resolve(popupPage);
        };
        this.popupWaiters.push(waiter);
      }));
    }

    return await raceTestAbort(new Promise<unknown>((resolve, reject) => {
      let settled = false;
      let predicateInFlight = false;
      let entry: {
        event: string;
        cancel: (err: Error) => void;
        inFlight?: () => boolean;
      } | null = null;
      const finish = (val: unknown) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        if (entry) this.activeWaitForEventCancelers.delete(entry);
        this.off(event, handler);
        resolve(val);
      };
      const fail = (err: unknown) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        if (entry) this.activeWaitForEventCancelers.delete(entry);
        this.off(event, handler);
        reject(err);
      };
      const handler = (...args: unknown[]) => {
        if (settled) return;
        const val = args.length <= 1 ? args[0] : args;
        if (!predicate) {
          finish(val);
          return;
        }
        try {
          const res = predicate(val);
          if (res && typeof (res as PromiseLike<unknown>).then === 'function') {
            predicateInFlight = true;
            Promise.resolve(res)
              .then((matched) => {
                predicateInFlight = false;
                if (matched) finish(val);
                else if (event === 'close' && this.closed) {
                  fail(new Error('Target page, context or browser has been closed'));
                }
              })
              .catch((err) => {
                predicateInFlight = false;
                fail(err);
              });
          } else if (res) {
            finish(val);
          }
        } catch (err) {
          fail(err);
        }
      };
      const timer =
        timeout === 0
          ? null
          : setTimeout(() => {
              fail(new TimeoutError(`waitForEvent('${event}') timed out after ${timeout}ms`));
            }, timeout);
      entry = { event, cancel: fail, inFlight: () => predicateInFlight };
      this.activeWaitForEventCancelers.add(entry);
      this.on(event, handler);
    }));
  }

  /** Internal: used by BrowserContextImpl to forward page events without skipping initial events on new child tabs. */
  attachContextForwarder(
    event: string,
    listener: (...args: any[]) => unknown,
    fromStart = false
  ): void {
    this.emitter.addEventListener(event, listener, false);
    if (event === 'dialog') {
      void this.ensureDialogLoop();
    } else if (event === 'popup') {
      this.ensurePopupLoop();
    } else if (event === 'console' || event === 'pageerror') {
      this.ensureConsoleFeed(fromStart);
    } else if (
      event === 'request' ||
      event === 'response' ||
      event === 'requestfinished' ||
      event === 'requestfailed'
    ) {
      this.ensureNetworkFeed(fromStart);
    } else if (event === 'download') {
      this.ensureDownloadFeed();
    }
  }

  async addLocatorHandler(
    locator: Locator,
    handler: (locator: Locator) => Promise<void> | void,
    options?: AddLocatorHandlerOptions
  ): Promise<void> {
    if (!isLocatorLike(locator)) {
      throw new Error('page.addLocatorHandler: locator must be a PlayRight Locator');
    }
    if (locator.sessionId !== this.sessionId) {
      throw new Error('page.addLocatorHandler: locator must belong to the same Page');
    }
    if (typeof handler !== 'function') {
      throw new Error('page.addLocatorHandler: handler must be a function');
    }
    const times = options?.times;
    if (times !== undefined) {
      if (typeof times !== 'number' || !Number.isFinite(times) || times < 0) {
        throw new Error(
          `page.addLocatorHandler: times must be a non-negative number, got ${String(times)}`
        );
      }
      if (times === 0) return;
    }
    this.locatorHandlers.push({
      locator,
      chainKey: JSON.stringify(locator.chain),
      handler,
      noWaitAfter: !!options?.noWaitAfter,
      remainingTimes: times,
      runningPromise: null,
    });
  }

  async removeLocatorHandler(locator: Locator): Promise<void> {
    if (!isLocatorLike(locator)) {
      throw new Error('page.removeLocatorHandler: locator must be a PlayRight Locator');
    }
    const chainKey = JSON.stringify(locator.chain);
    const removed: LocatorHandlerEntry[] = [];
    this.locatorHandlers = this.locatorHandlers.filter((entry) => {
      if (entry.chainKey === chainKey) {
        removed.push(entry);
        return false;
      }
      return true;
    });
    for (const entry of removed) {
      // Avoid self-deadlock when a handler calls removeLocatorHandler for itself.
      if (entry.runningPromise && entry !== this.activeLocatorHandlerEntry) {
        await entry.runningPromise.catch(() => undefined);
      }
    }
  }

  private async runLocatorHandlers(
    deadline: number,
    ranNoWaitAfter: Set<object>
  ): Promise<boolean> {
    if (this.activeLocatorHandlerEntry !== null || this.locatorHandlers.length === 0 || this.closed) {
      return false;
    }
    let anyRan = false;
    while (!this.closed && this.locatorHandlers.length > 0 && Date.now() < deadline) {
      let ranThisPass = false;
      const snapshot = [...this.locatorHandlers];
      for (const entry of snapshot) {
        if (!this.locatorHandlers.includes(entry)) continue;
        if (entry.noWaitAfter && ranNoWaitAfter.has(entry)) continue;
        if (Date.now() >= deadline) break;

        const visible = await entry.locator.isVisible();
        if (!visible) continue;
        if (!this.locatorHandlers.includes(entry)) continue;

        if (entry.remainingTimes !== undefined) {
          entry.remainingTimes -= 1;
          if (entry.remainingTimes <= 0) {
            this.locatorHandlers = this.locatorHandlers.filter((e) => e !== entry);
          }
        }
        if (entry.noWaitAfter) {
          ranNoWaitAfter.add(entry);
        }

        anyRan = true;
        ranThisPass = true;
        this.activeLocatorHandlerEntry = entry;
        let resolveRun!: () => void;
        entry.runningPromise = new Promise<void>((r) => {
          resolveRun = r;
        });
        try {
          await entry.handler(entry.locator);
          if (!entry.noWaitAfter) {
            const remaining = Math.max(1, deadline - Date.now());
            await entry.locator.waitFor({ state: 'hidden', timeout: remaining });
          }
        } finally {
          this.activeLocatorHandlerEntry = null;
          entry.runningPromise = null;
          resolveRun();
        }
      }
      if (!ranThisPass) break;
    }
    return anyRan;
  }

  private readonly locatorHandlerHooks: LocatorHandlerHooks = {
    hasLocatorHandlers: () => this.locatorHandlers.length > 0,
    isRunningLocatorHandler: () => this.activeLocatorHandlerEntry !== null,
    runLocatorHandlers: (deadline, ranNoWaitAfter) =>
      this.runLocatorHandlers(deadline, ranNoWaitAfter),
  };

  private rootLocator(): LocatorImpl {
    return (this.cachedRootLocator ??= new LocatorImpl(
      this.client,
      this.sessionId,
      [],
      () => this.defaultTimeout,
      this.settleMode,
      () => this.waitDialogReady(),
      (u) => {
        this.currentUrl = u;
      },
      this.locatorHandlerHooks,
      this.handleHost(),
      this,
      () => this.hasExplicitActionTimeout()
    ));
  }

  frameLocator(selector: string): FrameLocator {
    return new FrameLocatorImpl(this.locator(selector) as LocatorImpl);
  }

  async dragAndDrop(
    source: string,
    target: string,
    options?: DragToOptions & { strict?: boolean }
  ): Promise<void> {
    const strict = options?.strict ?? this.isStrictSelectors();
    const srcLoc = strict ? this.locator(source) : this.locator(source).first();
    const dstLoc = strict ? this.locator(target) : this.locator(target).first();
    await srcLoc.dragTo(dstLoc, withoutStrict(options));
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    return this.rootLocator().locator(selector, options);
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    return this.rootLocator().getByRole(role, options);
  }

  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.rootLocator().getByText(text, options);
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.rootLocator().getByLabel(text, options);
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.rootLocator().getByPlaceholder(text, options);
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.rootLocator().getByAltText(text, options);
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.rootLocator().getByTitle(text, options);
  }

  getByTestId(testId: string | RegExp): Locator {
    return this.rootLocator().getByTestId(testId);
  }
}

export interface PageImpl extends SelectorShorthandMethods {}

installSelectorShorthands(PageImpl.prototype);

// A test timeout names the call it interrupted (`page.goto`, `apiRequestContext.get`…). The
// background loops a page runs for its listeners are never the step a test waits on.
instrumentApi(PageImpl.prototype, 'page', undefined, [
  'refreshFramesAfterNavigation',
  'runPopupLoop',
  'ensureDialogLoop',
  'runDialogLoop',
  'ensureFileChooserLoop',
  'runFileChooserLoop',
  'syncWorkers',
  'flushWorkers',
  'readConsole',
  'flushConsole',
  'deliverConsole',
  'readNetwork',
  'flushNetwork',
  'deliverNetwork',
  'readFrameEvents',
  'flushFrames',
  'deliverFrames',
  'syncTelemetryWatermark',
  'currentNetworkSeq',
  'hydrateNavigationNetwork',
  'pollTerminalNetworkHeaders',
  'runRouteLoop',
  'syncFetchPatterns',
  'ensureWsRouteInstalled',
  'waitDialogReady',
  'flushNetworkNow',
  'flushHarRecorders',
  'cleanup',
  'finalizeVideo',
  'videoHandle',
  'captureTraceScreenshot',
  'captureTraceHtml',
  'flushTelemetryForTrace',
]);
