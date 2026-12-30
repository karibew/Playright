import fs from 'node:fs/promises';
import path from 'node:path';
import { instrumentApi } from './apiCall.ts';
import { APIRequestContextImpl } from './apiRequest.ts';
import { CDPSessionImpl } from './cdpSession.ts';
import { ClockImpl } from './clock.ts';
import type { UrlMatcher } from './frame.ts';
import type { HarRecorder } from './har.ts';
import { DaemonSocketClient, raceTestAbort, TimeoutError } from './ipc.ts';
import {
  DEFAULT_ACTION_TIMEOUT_MS,
  normalizeExtraHTTPHeaders,
  resolveInitScriptSource,
  sameUrlMatcher,
  toCdpFetchPattern,
  viewportOf,
  type RouteEntry,
} from './networkTypes.ts';
import { PageImpl } from './page.ts';
import { VideoImpl, WorkerImpl } from './pageObjects.ts';
import type { TracingContextHost, TracingImpl } from './tracing.ts';
import { PollingFeed, SimpleEventEmitter } from './utils.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import type { WsRouteEntry } from './ws_route.ts';
import type {
  AddCookieInput,
  APIRequestContext,
  BindingSource,
  Browser,
  BrowserContext,
  CDPSession,
  Clock,
  ConsoleMessage,
  Cookie,
  Dialog,
  EngineName,
  ExposeBindingOptions,
  Geolocation,
  HttpCredentials,
  Page,
  RecordHarOptions,
  Request,
  Response,
  Route,
  RouteFromHAROptions,
  StorageState,
  StorageStateOptions,
  Tracing,
  TracingGroupOptions,
  TracingStartChunkOptions,
  TracingStartOptions,
  TracingStopOptions,
  ViewportSize,
  WaitForEventOptions,
  WebSocketRoute,
  Worker,
} from './types.ts';

const FORWARDED_PAGE_EVENTS = new Set([
  'console',
  'pageerror',
  'dialog',
  'request',
  'response',
  'requestfinished',
  'requestfailed',
]);

/**
 * Thin synchronous `context.tracing` façade that defers importing `./tracing.ts` (and its
 * ZIP/HAR/redaction dependencies) until the first async tracing call.
 */
class LazyTracing implements Tracing {
  private readonly host: TracingContextHost;
  private impl: TracingImpl | null = null;
  private loading: Promise<TracingImpl> | null = null;
  private disposed = false;

  constructor(host: TracingContextHost) {
    this.host = host;
  }

  private async ensureImpl(): Promise<TracingImpl> {
    if (this.impl) return this.impl;
    if (!this.loading) {
      this.loading = import('./tracing.ts').then(({ TracingImpl }) => {
        const instance = new TracingImpl(this.host);
        if (this.disposed) {
          instance.dispose();
        }
        this.impl = instance;
        return instance;
      });
    }
    return this.loading;
  }

  isActive(): boolean {
    return this.impl?.isActive() ?? false;
  }

  dispose(): void {
    this.disposed = true;
    this.impl?.dispose();
  }

  async start(options?: TracingStartOptions): Promise<void> {
    const impl = await this.ensureImpl();
    return impl.start(options);
  }

  async startChunk(options?: TracingStartChunkOptions): Promise<void> {
    const impl = await this.ensureImpl();
    return impl.startChunk(options);
  }

  async stopChunk(options?: TracingStopOptions): Promise<void> {
    const impl = await this.ensureImpl();
    return impl.stopChunk(options);
  }

  async stop(options?: TracingStopOptions): Promise<void> {
    if (!this.impl && !this.loading) return;
    const impl = await this.ensureImpl();
    return impl.stop(options);
  }

  async group(name: string, options?: TracingGroupOptions): Promise<void> {
    if (!this.impl && !this.loading) return;
    const impl = await this.ensureImpl();
    return impl.group(name, options);
  }

  async groupEnd(): Promise<void> {
    if (!this.impl && !this.loading) return;
    const impl = await this.ensureImpl();
    return impl.groupEnd();
  }
}

export class BrowserContextImpl implements BrowserContext {
  /** Set by the runner right after the context is created. */
  request!: APIRequestContext;
  private browserRef: Browser | null = null;
  private primaryPage: PageImpl | null;
  private readonly contextSocketPath: string;
  private emptyContextPageFactory: (() => Promise<PageImpl>) | null = null;
  private emptyContextInitPromise: Promise<PageImpl> | null = null;
  private openPages: PageImpl[];
  private recordedVideos: VideoImpl[] = [];
  private readonly emitter = new SimpleEventEmitter();
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  private pageForwarders: Map<PageImpl, Map<string, (...args: any[]) => unknown>> = new Map();
  /** `browser.newContext()`: the leased page is handed out by the first `newPage()`. */
  private primaryDeferred = false;
  private contextRoutes: RouteEntry[] = [];
  private harRecorders: HarRecorder[] = [];
  private contextWsRoutes: WsRouteEntry[] = [];
  private contextWsInitScriptAdded = false;
  private contextWsInitScriptPromise: Promise<void> | null = null;
  private contextBindings: Map<
    string,
    {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      callback: (source: BindingSource, ...args: any[]) => any;
      needsHandle: boolean;
    }
  > = new Map();
  private clockImpl: ClockImpl | null = null;
  private tracingImpl: LazyTracing | null = null;
  private readonly activeWaitForEventCancelers = new Set<{
    event: string;
    cancel: (err: Error) => void;
    inFlight?: () => boolean;
  }>();
  private defaultTimeoutOverride?: number;
  private defaultNavigationTimeoutOverride?: number;
  private readonly initialActionTimeout?: number;
  private readonly initialNavigationTimeout?: number;
  /** The engine this context runs on (`browserName`). */
  engineName: EngineName = 'chromium';

  setDefaultTimeout(timeout: number): void {
    this.defaultTimeoutOverride = timeout;
  }

  setDefaultNavigationTimeout(timeout: number): void {
    this.defaultNavigationTimeoutOverride = timeout;
  }

  getDefaultTimeoutOverride(): number | undefined {
    return this.defaultTimeoutOverride;
  }

  getDefaultNavigationTimeoutOverride(): number | undefined {
    return this.defaultNavigationTimeoutOverride;
  }

  getInitialActionTimeout(): number | undefined {
    return this.initialActionTimeout;
  }

  getInitialNavigationTimeout(): number | undefined {
    return this.initialNavigationTimeout;
  }

  get clock(): Clock {
    if (!this.clockImpl) {
      this.clockImpl = new ClockImpl({
        addInitScript: (script) => this.addInitScript(script),
        evaluateInAllFrames: async (script: string, awaitPromise: boolean) => {
          const pages = this.openPages.filter((p) => !p.isClosed());
          await Promise.all(
            pages.map((p) => p.evaluateInAllFramesMainWorld(script, awaitPromise))
          );
        },
        browserName: () => this.engineName,
      });
    }
    return this.clockImpl;
  }

  get tracing(): Tracing {
    if (!this.tracingImpl) {
      this.tracingImpl = new LazyTracing({
        engineName: this.engineName,
        pagesForTrace: () => this.openPages,
        ownsTarget: (target: unknown) => {
          if (target === this || target === this.request) return true;
          if (target && typeof target === 'object') {
            const sid = (target as { sessionId?: unknown }).sessionId;
            if (typeof sid === 'string') {
              return this.openPages.some((p) => p.sessionId === sid);
            }
            const pageFn = (target as { page?: unknown }).page;
            if (typeof pageFn === 'function') {
              const p = (pageFn as () => unknown).call(target);
              return this.openPages.includes(p as PageImpl);
            }
          }
          return false;
        },
        pageIdForTarget: (target: unknown) => {
          if (target && typeof target === 'object') {
            const sid = (target as { sessionId?: unknown }).sessionId;
            if (typeof sid === 'string') return `page@${sid}`;
            const pageFn = (target as { page?: unknown }).page;
            if (typeof pageFn === 'function') {
              const p = (pageFn as () => unknown).call(target) as PageImpl | undefined;
              if (p && typeof p.sessionId === 'string') return `page@${p.sessionId}`;
            }
          }
          return undefined;
        },
        subscribeTraceEvents: (handlers) => {
          this.on('console', handlers.onConsole);
          this.on('pageerror', handlers.onPageError);
          this.on('response', handlers.onResponse);
          this.on('requestfailed', handlers.onRequestFailed);
          return () => {
            this.off('console', handlers.onConsole);
            this.off('pageerror', handlers.onPageError);
            this.off('response', handlers.onResponse);
            this.off('requestfailed', handlers.onRequestFailed);
          };
        },
      });
    }
    return this.tracingImpl;
  }

  /** Internal: whether `context.tracing` is currently recording. */
  isTracingActive(): boolean {
    return this.tracingImpl?.isActive() ?? false;
  }
  private closeHook: (() => Promise<void>) | null = null;
  private closed = false;
  private knownServiceWorkers: Map<string, WorkerImpl> = new Map();
  private readonly serviceWorkerFeed: PollingFeed;

  routeEntries(): RouteEntry[] {
    return this.contextRoutes;
  }

  wsRouteEntries(): WsRouteEntry[] {
    return this.contextWsRoutes;
  }

  /** Routes every page of the context, also pages opened later (as Playwright's `context.route`). */
  async route(
    url: UrlMatcher,
    handler: (route: Route, request: Request) => Promise<void> | void,
    options?: { times?: number }
  ): Promise<void> {
    assertSupportedOptions('context.route', options);
    const times = options?.times;
    if (times !== undefined && (!Number.isInteger(times) || times < 0)) {
      throw new Error(`context.route: options.times must be a non-negative integer, got ${String(times)}`);
    }
    if (times === 0) return;
    const entry: RouteEntry = {
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler,
      remainingTimes: times,
      onExhausted: () => {
        const idx = this.contextRoutes.indexOf(entry);
        if (idx >= 0) {
          this.contextRoutes.splice(idx, 1);
        }
      },
      onExhaustedAfter: () => {
        return this.syncPageRoutes().catch(() => undefined);
      },
    };
    this.contextRoutes.push(entry);
    await this.syncPageRoutes();
  }

  /** Serves matching requests from a HAR archive, or records live traffic when `options.update` is true. */
  async routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void> {
    assertSupportedOptions('context.routeFromHAR', options);
    const pattern = options?.url ?? '**/*';
    const { HarRecorder, HarRouter } = await import('./har.ts');
    if (options?.update) {
      const recorder = HarRecorder.fromRouteUpdateOptions(har, options, this.engineName);
      this.harRecorders.push(recorder);
      await this.route(pattern, (route, request) => recorder.handleUpdateRoute(route, request));
      return;
    }
    const router = await HarRouter.create(har, options);
    await this.route(pattern, (route, request) => router.handleRoute(route, request));
  }

  /** Internal: starts HAR recording for `recordHar` context / `use.recordHar` options. */
  async startHarRecording(options: RecordHarOptions, baseDir?: string): Promise<void> {
    const { HarRecorder } = await import('./har.ts');
    const recorder = HarRecorder.fromRecordHarOptions(options, baseDir, this.engineName);
    this.harRecorders.push(recorder);
    this.on('response', (res) => recorder.recordResponseEvent(res));
  }

  /** Intercepts WebSocket connections across every page in this context, pages opened later included. */
  async routeWebSocket(
    url: UrlMatcher,
    handler: (ws: WebSocketRoute) => Promise<void> | void
  ): Promise<void> {
    if (typeof handler !== 'function') {
      throw new Error('browserContext.routeWebSocket: handler must be a function');
    }
    this.contextWsRoutes.push({ matcher: url, handler });
    if (!this.contextWsInitScriptAdded) {
      if (!this.contextWsInitScriptPromise) {
        this.contextWsInitScriptPromise = (async () => {
          const { WS_ROUTE_INIT_SCRIPT } = await import('./ws_route.ts');
          await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
          this.contextWsInitScriptAdded = true;
        })().catch((err) => {
          this.contextWsInitScriptPromise = null;
          throw err;
        });
      }
      await this.contextWsInitScriptPromise;
    }
    for (const p of this.openPages) {
      if (!p.isClosed()) {
        await p.ensureWsRouteInstalled(true);
      }
    }
  }

  async unroute(
    url: UrlMatcher,
    handler?: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void> {
    this.contextRoutes = this.contextRoutes.filter(
      (r) => !sameUrlMatcher(r.matcher, url) || (handler !== undefined && r.handler !== handler)
    );
    await this.syncPageRoutes();
  }

  async unrouteAll(): Promise<void> {
    this.contextRoutes = [];
    await this.syncPageRoutes();
  }

  private async syncPageRoutes(): Promise<void> {
    for (const p of this.openPages) {
      if (!p.isClosed()) await p.syncFetchPatterns();
    }
  }

  /** For a context made by `browser.newContext()`: no page until `newPage()`. */
  deferPrimaryPage(): void {
    this.primaryDeferred = true;
  }

  onClose(hook: () => Promise<void>): void {
    this.closeHook = hook;
  }

  isClosed(): boolean {
    return this.closed;
  }

  /**
   * Creates a context with zero initial pages (used for a 0-page default CDP context
   * discovered by `connectOverCDP()`). `pages()` returns `[]` until `newPage()` creates
   * the first page via `onFirstNewPage`.
   */
  static createEmpty(opts: {
    socketPath: string;
    onFirstNewPage: () => Promise<PageImpl>;
    actionTimeout?: number;
    navigationTimeout?: number;
  }): BrowserContextImpl {
    return new BrowserContextImpl(null, opts);
  }

  constructor(
    page: PageImpl | null,
    emptyOpts?: {
      socketPath: string;
      onFirstNewPage: () => Promise<PageImpl>;
      actionTimeout?: number;
      navigationTimeout?: number;
    }
  ) {
    this.primaryPage = page;
    this.openPages = page ? [page] : [];
    if (page) {
      this.contextSocketPath = page.socketPath;
      const primaryVideo = page.videoHandle();
      if (primaryVideo) {
        this.recordedVideos.push(primaryVideo);
      }
      if (page.initOptions.actionTimeout !== undefined) {
        this.initialActionTimeout = page.initOptions.actionTimeout;
      }
      if (page.initOptions.navigationTimeout !== undefined) {
        this.initialNavigationTimeout = page.initOptions.navigationTimeout;
      }
    } else {
      if (!emptyOpts) {
        throw new Error('BrowserContextImpl: empty context requires socketPath and onFirstNewPage');
      }
      this.contextSocketPath = emptyOpts.socketPath;
      this.emptyContextPageFactory = emptyOpts.onFirstNewPage;
      if (emptyOpts.actionTimeout !== undefined) {
        this.initialActionTimeout = emptyOpts.actionTimeout;
      }
      if (emptyOpts.navigationTimeout !== undefined) {
        this.initialNavigationTimeout = emptyOpts.navigationTimeout;
      }
    }
    this.serviceWorkerFeed = new PollingFeed({
      socketPath: this.contextSocketPath,
      isClosed: () => this.closed || !this.primaryPage || this.primaryPage.isClosed(),
      onPoll: async (feed) => {
        if (!this.primaryPage) return;
        const resp = await feed.send(this.primaryPage.sessionId, 'list_service_workers');
        this.reconcileServiceWorkers(resp.data?.payload);
      },
    });
    if (page) {
      page.setBrowserContext(this);
    }
  }

  private requirePrimaryPage(method: string): PageImpl {
    if (!this.primaryPage) {
      throw new Error(
        `browserContext.${method}: context has no open pages yet; call context.newPage() first`
      );
    }
    return this.primaryPage;
  }

  /**
   * Registers a fallback page factory used if all open pages in this context are closed
   * and `newPage()` is called again (e.g. discovered `connectOverCDP()` contexts).
   */
  setEmptyContextPageFactory(factory: () => Promise<PageImpl>): void {
    this.emptyContextPageFactory = factory;
  }

  /**
   * Registers pre-existing pages discovered during `connectOverCDP()` without emitting
   * spurious `'page'` events.
   */
  attachDiscoveredPages(extraPages: PageImpl[]): void {
    for (const page of extraPages) {
      if (this.openPages.some((p) => p.sessionId === page.sessionId)) continue;
      if (!this.primaryPage) {
        this.primaryPage = page;
      }
      const video = page.videoHandle();
      if (video) {
        this.recordedVideos.push(video);
      }
      page.setBrowserContext(this);
      this.openPages.push(page);
    }
  }

  videos(): VideoImpl[] {
    return [...this.recordedVideos];
  }

  /** `viewport` is the one the daemon reported for the child session. */
  async attachChildSession(
    sessionId: string,
    viewport: ViewportSize | null,
    opener: PageImpl | null = null,
    videoPath: string | null = null
  ): Promise<PageImpl> {
    const existing = this.openPages.find((p) => p.sessionId === sessionId);
    if (existing) {
      return existing;
    }
    const primary = this.requirePrimaryPage('attachChildSession');
    const childClient = new DaemonSocketClient(primary.socketPath);
    const child = new PageImpl(childClient, primary.socketPath, sessionId, {
      ...primary.initOptions,
      ownsClient: true,
      isPrimary: false,
      viewport,
      opener,
      videoPath,
    });
    const childVideo = child.videoHandle();
    if (childVideo) {
      this.recordedVideos.push(childVideo);
    }
    child.setBrowserContext(this);
    this.openPages.push(child);
    try {
      const resp = await child.client.send(child.sessionId, 'locator_query', {
        query: { query: 'page_url' },
      });
      if (resp.data?.payload) {
        child.setKnownUrl(String(resp.data.payload));
      }
    } catch {
      // Best-effort initial URL sync for freshly spawned popup/tab
    }
    if (this.contextRoutes.length > 0) await child.syncFetchPatterns();
    if (this.contextWsRoutes.length > 0) await child.ensureWsRouteInstalled(true);
    for (const [name, entry] of this.contextBindings) {
      await child.registerExposedBinding(name, entry.callback, entry.needsHandle, true);
    }
    this.attachAllForwardersToPage(child, true);
    // Resolve one-shot page waiters before starting a poll that could claim a later popup.
    this.emit('page', child);
    if (this.hasPageWaiters()) {
      child.ensurePopupLoop();
    }
    return child;
  }

  private hasListeners(event: string): boolean {
    return this.emitter.hasListeners(event);
  }

  private activePages(): PageImpl[] {
    return this.openPages.filter(
      (p) => !p.isClosed() && !(this.primaryDeferred && p === this.primaryPage)
    );
  }

  private attachForwarder(page: PageImpl, event: string, fromStart: boolean): void {
    if (!FORWARDED_PAGE_EVENTS.has(event) || page.isClosed()) return;
    let byEvent = this.pageForwarders.get(page);
    if (!byEvent) {
      byEvent = new Map();
      this.pageForwarders.set(page, byEvent);
    }
    if (byEvent.has(event)) return;
    const fwd =
      event === 'dialog'
        ? (dialog: Dialog) => this.emitAsync('dialog', dialog)
        : (...args: unknown[]) => this.emit(event, ...args);
    byEvent.set(event, fwd);
    page.attachContextForwarder(event, fwd, fromStart);
  }

  private attachAllForwardersToPage(page: PageImpl, fromStart: boolean): void {
    for (const event of FORWARDED_PAGE_EVENTS) {
      if (this.hasListeners(event)) {
        this.attachForwarder(page, event, fromStart);
      }
    }
  }

  private detachForwarderFromAllPages(event: string): void {
    for (const [page, byEvent] of this.pageForwarders) {
      const fwd = byEvent.get(event);
      if (fwd) {
        byEvent.delete(event);
        page.off(event, fwd);
      }
      if (byEvent.size === 0) {
        this.pageForwarders.delete(page);
      }
    }
  }

  private detachAllForwardersFromPage(page: PageImpl): void {
    const byEvent = this.pageForwarders.get(page);
    if (!byEvent) return;
    for (const [event, fwd] of byEvent) {
      page.off(event, fwd);
    }
    this.pageForwarders.delete(page);
  }

  private emit(event: string, ...args: unknown[]): void {
    this.emitter.emitEvent(event, args, (ev) => {
      if (FORWARDED_PAGE_EVENTS.has(ev) && !this.hasListeners(ev)) {
        this.detachForwarderFromAllPages(ev);
      }
    });
  }

  private async emitAsync(event: string, ...args: unknown[]): Promise<void> {
    await this.emitter.emitEventAsync(event, args, (ev) => {
      if (FORWARDED_PAGE_EVENTS.has(ev) && !this.hasListeners(ev)) {
        this.detachForwarderFromAllPages(ev);
      }
    });
  }

  hasPageWaiters(): boolean {
    return this.hasListeners('page');
  }

  unregisterPage(page: PageImpl): void {
    this.detachAllForwardersFromPage(page);
    this.openPages = this.openPages.filter((p) => p !== page);
    if (this.primaryPage === page) {
      this.primaryPage = this.openPages.find((p) => !p.isClosed()) ?? null;
      if (this.primaryPage === null) {
        this.primaryDeferred = false;
      }
    }
  }

  async newPage(): Promise<Page> {
    if (this.closed) {
      throw new Error('browserContext.newPage: Target page, context or browser has been closed');
    }
    if (!this.primaryPage && this.emptyContextPageFactory) {
      if (!this.emptyContextInitPromise) {
        const factory = this.emptyContextPageFactory;
        this.emptyContextInitPromise = (async () => {
          const page = await factory();
          if (this.closed) {
            await page.cleanup().catch(() => undefined);
            page.markClosed();
            throw new Error(
              'browserContext.newPage: Target page, context or browser has been closed'
            );
          }
          this.primaryPage = page;
          const video = page.videoHandle();
          if (video) {
            this.recordedVideos.push(video);
          }
          page.setBrowserContext(this);
          if (!this.openPages.includes(page)) {
            this.openPages.push(page);
          }
          if (this.contextRoutes.length > 0) await page.syncFetchPatterns();
          if (this.contextWsRoutes.length > 0) await page.ensureWsRouteInstalled(true);
          for (const [name, entry] of this.contextBindings) {
            await page.registerExposedBinding(name, entry.callback, entry.needsHandle, true);
          }
          if (this.closed) {
            await page.cleanup().catch(() => undefined);
            page.markClosed();
            throw new Error(
              'browserContext.newPage: Target page, context or browser has been closed'
            );
          }
          this.attachAllForwardersToPage(page, false);
          this.emit('page', page);
          if (this.hasPageWaiters()) {
            page.ensurePopupLoop();
          }
          return page;
        })().finally(() => {
          this.emptyContextInitPromise = null;
        });
        return await this.emptyContextInitPromise;
      }
      await this.emptyContextInitPromise;
      if (this.closed) {
        throw new Error('browserContext.newPage: Target page, context or browser has been closed');
      }
    }
    if (this.primaryDeferred && this.primaryPage) {
      this.primaryDeferred = false;
      this.attachAllForwardersToPage(this.primaryPage, false);
      this.emit('page', this.primaryPage);
      if (this.hasPageWaiters()) {
        this.primaryPage.ensurePopupLoop();
      }
      return this.primaryPage;
    }
    const primary = this.requirePrimaryPage('newPage');
    const resp = await primary.client.send(primary.sessionId, 'context_new_page');
    const payload = resp.data?.payload as
      | { session_id?: string; viewport?: unknown; video_path?: string | null }
      | undefined;
    if (!payload?.session_id) {
      throw new Error('context_new_page did not return a child session_id');
    }
    return await this.attachChildSession(
      payload.session_id,
      viewportOf(payload.viewport),
      null,
      payload.video_path ?? null
    );
  }

  pages(): Page[] {
    return this.activePages();
  }

  serviceWorkers(): Worker[] {
    if (!this.closed) {
      void this.syncServiceWorkers();
    }
    return [...this.knownServiceWorkers.values()];
  }

  private ensureServiceWorkerFeed(): void {
    this.serviceWorkerFeed.ensure(true);
  }

  private stopServiceWorkerFeed(): void {
    this.serviceWorkerFeed.stop();
  }

  async syncServiceWorkers(): Promise<void> {
    if (this.closed || !this.primaryPage || this.primaryPage.isClosed()) return;
    const sock = this.serviceWorkerFeed.client ?? this.primaryPage.client;
    try {
      const resp = await sock.send(this.primaryPage.sessionId, 'list_service_workers');
      this.reconcileServiceWorkers(resp.data?.payload);
    } catch {
      // Best-effort service worker sync
    }
  }

  private flushServiceWorkers(): Promise<void> {
    return this.serviceWorkerFeed.flush();
  }

  private reconcileServiceWorkers(raw: unknown): void {
    if (!Array.isArray(raw) || !this.primaryPage) return;
    const primary = this.primaryPage;
    const liveIds = new Set<string>();
    const newlyAdded: WorkerImpl[] = [];
    for (const item of raw as Array<{ worker_id?: string; url?: string }>) {
      if (!item || typeof item.worker_id !== 'string' || !item.worker_id) continue;
      liveIds.add(item.worker_id);
      if (!this.knownServiceWorkers.has(item.worker_id)) {
        const w = new WorkerImpl(
          primary.client,
          primary.sessionId,
          item.worker_id,
          typeof item.url === 'string' ? item.url : '',
          () => this.defaultTimeoutOverride ?? this.initialActionTimeout ?? DEFAULT_ACTION_TIMEOUT_MS
        );
        this.knownServiceWorkers.set(item.worker_id, w);
        newlyAdded.push(w);
      }
    }
    for (const [id, worker] of [...this.knownServiceWorkers.entries()]) {
      if (!liveIds.has(id)) {
        this.knownServiceWorkers.delete(id);
        worker.markClosed();
      }
    }
    for (const w of newlyAdded) {
      this.emit('serviceworker', w);
    }
  }

  on(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  on(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  on(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  on(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  on(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  on(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  on(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  on(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.addEventListener(event, listener, false);
    if (event === 'page') {
      for (const p of this.activePages()) {
        p.ensurePopupLoop();
      }
    } else if (event === 'serviceworker') {
      this.ensureServiceWorkerFeed();
    } else if (FORWARDED_PAGE_EVENTS.has(event)) {
      for (const p of this.activePages()) {
        this.attachForwarder(p, event, false);
      }
    }
    return this;
  }

  once(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  once(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  once(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  once(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  once(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  once(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  once(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  once(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.addEventListener(event, listener, true);
    if (event === 'page') {
      for (const p of this.activePages()) {
        p.ensurePopupLoop();
      }
    } else if (event === 'serviceworker') {
      this.ensureServiceWorkerFeed();
    } else if (FORWARDED_PAGE_EVENTS.has(event)) {
      for (const p of this.activePages()) {
        this.attachForwarder(p, event, false);
      }
    }
    return this;
  }

  off(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  off(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  off(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  off(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  off(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  off(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  off(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  off(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.removeEventListener(event, listener);
    if (event === 'serviceworker' && !this.hasListeners('serviceworker')) {
      this.stopServiceWorkerFeed();
    }
    if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
      this.detachForwarderFromAllPages(event);
    }
    return this;
  }

  addListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  addListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  addListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  addListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  addListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  addListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  addListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  addListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  addListener(event: string, listener: (...args: any[]) => unknown): this {
    return this.on(event, listener);
  }

  removeListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  removeListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  removeListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  removeListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  removeListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  removeListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  removeListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  removeListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  removeListener(event: string, listener: (...args: any[]) => unknown): this {
    return this.off(event, listener);
  }

  prependListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  prependListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  prependListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  prependListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  prependListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  prependListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  prependListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  prependListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  prependListener(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.prependEventListener(event, listener, false);
    if (event === 'page') {
      for (const p of this.activePages()) {
        p.ensurePopupLoop();
      }
    } else if (event === 'serviceworker') {
      this.ensureServiceWorkerFeed();
    } else if (FORWARDED_PAGE_EVENTS.has(event)) {
      for (const p of this.activePages()) {
        this.attachForwarder(p, event, false);
      }
    }
    return this;
  }

  setBrowser(browser: Browser): void {
    this.browserRef = browser;
  }

  browser(): Browser | null {
    return this.browserRef;
  }

  backgroundPages(): Page[] {
    return [];
  }

  listenerCount(event: string): number {
    return this.emitter.listenerCount(event);
  }

  async setStorageState(storageState: string | StorageState): Promise<void> {
    const raw: unknown =
      typeof storageState === 'string'
        ? JSON.parse(await fs.readFile(storageState, 'utf8'))
        : storageState;
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
      throw new Error('browserContext.setStorageState: expected a StorageState object or path to a JSON file');
    }
    const resolved = raw as StorageState;
    // Clear existing cookies first so switching identities never leaks prior session credentials.
    await this.clearCookies();
    if (Array.isArray(resolved.cookies) && resolved.cookies.length > 0) {
      await this.addCookies(resolved.cookies);
    }
    if (Array.isArray(resolved.origins) && resolved.origins.length > 0) {
      const origins = resolved.origins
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
        const primary = this.requirePrimaryPage('setStorageState');
        await primary.client.send(
          primary.sessionId,
          'context_seed_storage_origins',
          { origins }
        );
      }
    }
  }

  removeAllListeners(event?: string): this {
    if (event === undefined) {
      this.emitter.clearAll();
      this.stopServiceWorkerFeed();
      for (const forwarded of FORWARDED_PAGE_EVENTS) {
        this.detachForwarderFromAllPages(forwarded);
      }
    } else {
      this.emitter.removeAllEventListeners(event);
      if (event === 'serviceworker') {
        this.stopServiceWorkerFeed();
      }
      if (FORWARDED_PAGE_EVENTS.has(event)) {
        this.detachForwarderFromAllPages(event);
      }
    }
    return this;
  }

  waitForEvent(event: 'page', optionsOrPredicate?: WaitForEventOptions<Page>): Promise<Page>;
  waitForEvent(
    event: 'serviceworker',
    optionsOrPredicate?: WaitForEventOptions<Worker>
  ): Promise<Worker>;
  waitForEvent(event: 'close', optionsOrPredicate?: WaitForEventOptions<BrowserContext>): Promise<BrowserContext>;
  waitForEvent(event: 'console', optionsOrPredicate?: WaitForEventOptions<ConsoleMessage>): Promise<ConsoleMessage>;
  waitForEvent(event: 'pageerror', optionsOrPredicate?: WaitForEventOptions<Error>): Promise<Error>;
  waitForEvent(event: 'dialog', optionsOrPredicate?: WaitForEventOptions<Dialog>): Promise<Dialog>;
  waitForEvent(event: 'request', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: 'response', optionsOrPredicate?: WaitForEventOptions<Response>): Promise<Response>;
  waitForEvent(event: 'requestfinished', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: 'requestfailed', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<unknown>): Promise<unknown>;
  async waitForEvent(
    event: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    optionsOrPredicate?: WaitForEventOptions<any>
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
  ): Promise<any> {
    const predicate =
      typeof optionsOrPredicate === 'function'
        ? optionsOrPredicate
        : optionsOrPredicate?.predicate;
    if (this.closed) {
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
    const timeout =
      rawTimeout ?? this.defaultTimeoutOverride ?? this.initialActionTimeout ?? DEFAULT_ACTION_TIMEOUT_MS;
    return await raceTestAbort(
      new Promise<unknown>((resolve, reject) => {
        let settled = false;
        let predicateInFlight = false;
        let cancelerEntry: {
          event: string;
          cancel: (err: Error) => void;
          inFlight?: () => boolean;
        } | null = null;
        const finish = (val: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (cancelerEntry) this.activeWaitForEventCancelers.delete(cancelerEntry);
          this.off(event, handler);
          resolve(val);
        };
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (cancelerEntry) this.activeWaitForEventCancelers.delete(cancelerEntry);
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
                fail(new TimeoutError(`context.waitForEvent('${event}') timed out after ${timeout}ms`));
              }, timeout);
        cancelerEntry = { event, cancel: fail, inFlight: () => predicateInFlight };
        this.activeWaitForEventCancelers.add(cancelerEntry);
        this.on(event, handler);
      })
    );
  }

  private normalizeCookies(raw: unknown): Cookie[] {
    if (!Array.isArray(raw)) return [];
    return raw.map((c) => {
      const rec = c as Partial<Cookie>;
      return {
        name: String(rec.name ?? ''),
        value: String(rec.value ?? ''),
        domain: String(rec.domain ?? ''),
        path: String(rec.path ?? '/'),
        expires: typeof rec.expires === 'number' ? rec.expires : -1,
        httpOnly: !!rec.httpOnly,
        secure: !!rec.secure,
        sameSite:
          rec.sameSite === 'Strict' || rec.sameSite === 'Lax' || rec.sameSite === 'None'
            ? rec.sameSite
            : 'Lax',
      };
    });
  }

  async cookies(urls?: string | string[]): Promise<Cookie[]> {
    if (!this.primaryPage) return [];
    const urlList = urls === undefined ? [] : Array.isArray(urls) ? urls : [urls];
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_get_cookies',
      { urls: urlList }
    );
    return this.normalizeCookies(resp.data?.payload);
  }

  async addCookies(cookies: AddCookieInput[]): Promise<void> {
    const primary = this.requirePrimaryPage('addCookies');
    await primary.client.send(primary.sessionId, 'context_add_cookies', {
      cookies,
    });
  }

  async clearCookies(options?: {
    name?: string | RegExp;
    domain?: string | RegExp;
    path?: string | RegExp;
  }): Promise<void> {
    assertSupportedOptions('context.clearCookies', options);
    const primary = this.requirePrimaryPage('clearCookies');
    const hasFilter =
      options !== undefined &&
      (options.name !== undefined || options.domain !== undefined || options.path !== undefined);
    if (!hasFilter) {
      await primary.client.send(primary.sessionId, 'context_clear_cookies');
      return;
    }
    const current = await this.cookies();
    const matches = (value: string, filter: string | RegExp | undefined): boolean => {
      if (filter === undefined) return true;
      if (filter instanceof RegExp) {
        filter.lastIndex = 0;
        return filter.test(value);
      }
      return value === filter;
    };
    const doomed = current
      .filter(
        (c) =>
          matches(c.name, options.name) &&
          matches(c.domain, options.domain) &&
          matches(c.path, options.path)
      )
      .map((c) => ({
        name: c.name,
        domain: c.domain,
        path: c.path,
      }));
    if (doomed.length > 0) {
      await primary.client.send(primary.sessionId, 'context_delete_cookies', {
        cookies: doomed,
      });
    }
  }

  async grantPermissions(permissions: string[], options?: { origin?: string }): Promise<void> {
    assertSupportedOptions('context.grantPermissions', options);
    const primary = this.requirePrimaryPage('grantPermissions');
    await primary.client.send(primary.sessionId, 'context_grant_permissions', {
      permissions,
      origin: options?.origin ?? null,
    });
  }

  async clearPermissions(): Promise<void> {
    const primary = this.requirePrimaryPage('clearPermissions');
    await primary.client.send(primary.sessionId, 'context_clear_permissions');
  }

  async setOffline(offline: boolean): Promise<void> {
    const primary = this.requirePrimaryPage('setOffline');
    await primary.client.send(primary.sessionId, 'context_set_offline', {
      offline: Boolean(offline),
    });
  }

  async setGeolocation(geolocation: Geolocation | null): Promise<void> {
    const primary = this.requirePrimaryPage('setGeolocation');
    await primary.client.send(primary.sessionId, 'context_set_geolocation', {
      geolocation:
        geolocation === null
          ? null
          : {
              latitude: geolocation.latitude,
              longitude: geolocation.longitude,
              ...(geolocation.accuracy !== undefined ? { accuracy: geolocation.accuracy } : {}),
            },
    });
  }

  async setHTTPCredentials(httpCredentials: HttpCredentials | null): Promise<void> {
    const primary = this.requirePrimaryPage('setHTTPCredentials');
    await primary.client.send(primary.sessionId, 'context_set_http_credentials', {
      http_credentials: httpCredentials === null ? null : httpCredentials,
    });
  }

  async setExtraHTTPHeaders(headers: Record<string, string>): Promise<void> {
    const copy = normalizeExtraHTTPHeaders('browserContext.setExtraHTTPHeaders', headers);
    const primary = this.requirePrimaryPage('setExtraHTTPHeaders');
    await primary.client.send(primary.sessionId, 'context_set_extra_headers', {
      headers: copy,
    });
    if (this.request instanceof APIRequestContextImpl) {
      this.request.setExtraHTTPHeaders(copy);
    }
  }

  async addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void> {
    const resolved = await resolveInitScriptSource(script, arg);
    const primary = this.requirePrimaryPage('addInitScript');
    await primary.client.send(primary.sessionId, 'context_add_init_script', {
      script: resolved,
      page_only: false,
    });
  }

  hasExposedBinding(name: string): boolean {
    return this.contextBindings.has(name);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async exposeFunction(name: string, callback: (...args: any[]) => any): Promise<void> {
    if (typeof callback !== 'function') {
      throw new Error('browserContext.exposeFunction: callback must be a function');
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
      throw new Error('browserContext.exposeBinding: name must be a non-empty string');
    }
    if (typeof callback !== 'function') {
      throw new Error('browserContext.exposeBinding: callback must be a function');
    }
    if (this.contextBindings.has(name)) {
      throw new Error(`Function "${name}" has been already registered`);
    }
    for (const p of this.openPages) {
      if (!p.isClosed() && p.hasExposedBinding(name)) {
        throw new Error(`Function "${name}" has been already registered in one of the pages`);
      }
    }
    const needsHandle = !!options?.handle;
    this.contextBindings.set(name, { callback, needsHandle });
    const registeredPages: PageImpl[] = [];
    try {
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          await p.registerExposedBinding(name, callback, needsHandle, true);
          registeredPages.push(p);
        }
      }
    } catch (err) {
      this.contextBindings.delete(name);
      for (const p of registeredPages) {
        p.unregisterExposedBindingLocal(name);
      }
      throw err;
    }
  }

  async storageState(options?: StorageStateOptions): Promise<StorageState> {
    assertSupportedOptions('context.storageState', options);
    const primary = this.requirePrimaryPage('storageState');
    const resp = await primary.client.send(primary.sessionId, 'context_storage_state', {
      indexed_db: !!options?.indexedDB,
    });
    const raw = (resp.data?.payload ?? {}) as {
      cookies?: unknown;
      origins?: StorageState['origins'];
    };
    const state: StorageState = {
      cookies: this.normalizeCookies(raw.cookies),
      origins: Array.isArray(raw.origins) ? raw.origins : [],
    };
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, JSON.stringify(state, null, 2), { mode: 0o600 });
      try {
        await fs.chmod(options.path, 0o600);
      } catch {
        // Best-effort on platforms/filesystems without POSIX chmod.
      }
    }
    return state;
  }

  async newCDPSession(page: Page): Promise<CDPSession> {
    if (!(page instanceof PageImpl) || !this.openPages.includes(page)) {
      throw new Error('browserContext.newCDPSession: page must be a page of this context');
    }
    if (page.isClosed()) {
      throw new Error('browserContext.newCDPSession: the page has been closed');
    }
    return CDPSessionImpl.attach({
      client: page.client,
      socketPath: page.socketPath,
      sessionId: page.sessionId,
    });
  }

  async close(): Promise<void> {
    if (this.closed) return;
    let harFlushError: unknown = null;
    if (this.harRecorders.length > 0) {
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          await p.flushNetworkNow().catch(() => undefined);
        }
      }
      const recorders = this.harRecorders.splice(0);
      for (const recorder of recorders) {
        try {
          await recorder.flush();
        } catch (err) {
          if (harFlushError === null) harFlushError = err;
        }
      }
    }
    for (const p of this.openPages) {
      if (!p.isClosed()) {
        try {
          await p.flushHarRecorders();
        } catch (err) {
          if (harFlushError === null) harFlushError = err;
        }
      }
    }
    this.closed = true;
    const cancelWaiters = (includeClose: boolean) => {
      if (this.activeWaitForEventCancelers.size === 0) return;
      const closedErr = new Error('Target page, context or browser has been closed');
      for (const entry of [...this.activeWaitForEventCancelers]) {
        if (!includeClose && entry.event === 'close') continue;
        if (includeClose && entry.event === 'close' && entry.inFlight?.()) continue;
        this.activeWaitForEventCancelers.delete(entry);
        entry.cancel(closedErr);
      }
    };
    cancelWaiters(false);
    this.tracingImpl?.dispose();
    if (this.request && typeof this.request.dispose === 'function') {
      await this.request.dispose({ reason: 'Browser context closed.' }).catch(() => {});
    }
    this.stopServiceWorkerFeed();
    for (const sw of this.knownServiceWorkers.values()) {
      sw.markClosed();
    }
    this.knownServiceWorkers.clear();
    for (const forwarded of FORWARDED_PAGE_EVENTS) {
      this.detachForwarderFromAllPages(forwarded);
    }
    this.contextWsRoutes = [];
    this.contextWsInitScriptPromise = null;
    const children = this.openPages.filter((p) => p !== this.primaryPage);
    for (const child of children) {
      await child.close();
    }
    if (this.primaryPage) {
      const primary = this.primaryPage;
      if (primary.closeSessionOnClose) {
        await primary.close();
      } else {
        await primary.cleanup();
        primary.markClosed();
      }
    }
    if (this.closeHook) {
      const hook = this.closeHook;
      this.closeHook = null;
      await hook();
    }
    this.emit('close', this);
    cancelWaiters(true);
    this.emitter.clearAll();
    if (harFlushError !== null) {
      throw harFlushError;
    }
  }

  /**
   * Local-only teardown used by `connectOverCDP()` when `browser.close()` disconnects from an
   * external browser without closing pre-existing external tabs.
   */
  async cleanupLocal(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    const cancelWaiters = (includeClose: boolean) => {
      if (this.activeWaitForEventCancelers.size === 0) return;
      const closedErr = new Error('Target page, context or browser has been closed');
      for (const entry of [...this.activeWaitForEventCancelers]) {
        if (!includeClose && entry.event === 'close') continue;
        if (includeClose && entry.event === 'close' && entry.inFlight?.()) continue;
        this.activeWaitForEventCancelers.delete(entry);
        entry.cancel(closedErr);
      }
    };
    cancelWaiters(false);
    this.tracingImpl?.dispose();
    if (this.request && typeof this.request.dispose === 'function') {
      await this.request.dispose({ reason: 'Browser disconnected.' }).catch(() => {});
    }
    this.stopServiceWorkerFeed();
    for (const sw of this.knownServiceWorkers.values()) {
      sw.markClosed();
    }
    this.knownServiceWorkers.clear();
    for (const forwarded of FORWARDED_PAGE_EVENTS) {
      this.detachForwarderFromAllPages(forwarded);
    }
    this.contextWsRoutes = [];
    this.contextWsInitScriptPromise = null;
    for (const page of [...this.openPages]) {
      await page.cleanup().catch(() => undefined);
      page.markClosed();
    }
    this.closeHook = null;
    this.emit('close', this);
    cancelWaiters(true);
    this.emitter.clearAll();
  }
}

instrumentApi(BrowserContextImpl.prototype, 'browserContext', undefined, [
  'setBrowser',
  'setEmptyContextPageFactory',
  'attachChildSession',
  'attachDiscoveredPages',
  'cleanupLocal',
  'syncPageRoutes',
  'syncServiceWorkers',
  'flushServiceWorkers',
  'videos',
  'startHarRecording',
  'isTracingActive',
]);
