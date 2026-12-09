import fs from 'node:fs/promises';
import path from 'node:path';
import { abortableDelay, DaemonSocketClient, raceTestAbort } from './ipc.ts';
import { FrameLocatorImpl, LocatorImpl } from './locator.ts';
import type {
  AddCookieInput,
  APIRequestContext,
  APIRequestOptions,
  APIResponse,
  AriaRole,
  BrowserContext,
  ByRoleOptions,
  Cookie,
  ConsoleMessage,
  Dialog,
  DialogType,
  EmulateMediaOptions,
  ForceTimeoutOptions,
  FrameLocator,
  Keyboard,
  LoadState,
  Locator,
  LocatorFilterOptions,
  Mouse,
  Page,
  Request,
  Response,
  Route,
  RouteFulfillOptions,
  ScreenshotOptions,
  StorageState,
  TimeoutOption,
} from './types.ts';

interface RouteEntry {
  matcher: string | RegExp;
  cdpPattern: string;
  handler: (route: Route, request: Request) => Promise<void> | void;
}

interface InterceptPayload {
  intercept_id: string;
  url: string;
  method: string;
  resource_type: string;
  headers: Record<string, string>;
  post_data?: string | null;
}

function globToRegex(glob: string): RegExp {
  let out = '';
  for (let i = 0; i < glob.length; i++) {
    const ch = glob[i];
    if (ch === '*' && glob[i + 1] === '*') {
      if (glob[i + 2] === '/') {
        out += '(?:.*/)?';
        i += 2;
      } else {
        out += '.*';
        i++;
      }
    } else if (ch === '*') {
      out += '[^/]*';
    } else if (ch === '?') {
      out += '.';
    } else if ('/.+^$()[]{}|\\'.includes(ch)) {
      out += '\\' + ch;
    } else {
      out += ch;
    }
  }
  return new RegExp(`^${out}$`);
}

function matchesUrlPattern(url: string, pattern: string | RegExp): boolean {
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(url);
  }
  if (!pattern.includes('*') && !pattern.includes('?')) {
    return url.includes(pattern);
  }
  const rx = globToRegex(pattern);
  if (rx.test(url)) return true;
  if (pattern.startsWith('/')) {
    try {
      const parsed = new URL(url);
      return rx.test(`${parsed.pathname}${parsed.search}`);
    } catch {
      return false;
    }
  }
  return false;
}

function toCdpFetchPattern(pattern: string | RegExp): string {
  if (pattern instanceof RegExp) return '*';
  const normalized = pattern.replace(/\*\*\//g, '*');
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(normalized)) {
    return normalized;
  }
  if (normalized.startsWith('/')) {
    return `*://*${normalized}*`;
  }
  return `*${normalized}*`;
}

function normalizeFnSource(raw: string): string {
  const trimmed = raw.trim();
  if (
    /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed) ||
    /^(?:async\s*)?\([^)]*\)\s*=>/.test(trimmed) ||
    /^(?:async\s+)?function\b/.test(trimmed) ||
    /^\(/.test(trimmed)
  ) {
    return trimmed;
  }
  if (/^async\b/.test(trimmed)) {
    const rest = trimmed.slice('async'.length).trimStart();
    if (/^[A-Za-z_$][\w$]*\s*\(/.test(rest) || rest.startsWith('(')) {
      return `async function ${rest}`;
    }
  } else if (/^[A-Za-z_$][\w$]*\s*\(/.test(trimmed)) {
    return `function ${trimmed}`;
  }
  return trimmed;
}

async function resolveInitScriptSource<Arg = unknown>(
  script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
  arg?: Arg
): Promise<string> {
  if (typeof script === 'function') {
    return `(${normalizeFnSource(script.toString())})(${arg !== undefined ? JSON.stringify(arg) : ''});`;
  }
  if (arg !== undefined) {
    throw new Error('addInitScript only accepts an argument when script is a function');
  }
  if (typeof script === 'string') {
    return script;
  }
  if (script && typeof script === 'object') {
    if (typeof script.content === 'string') {
      return script.content;
    }
    if (typeof script.path === 'string') {
      return await fs.readFile(path.resolve(script.path), 'utf8');
    }
  }
  throw new Error('addInitScript requires a function, string, or { path | content }');
}

export const PAGE_BRAND = Symbol.for('playright.PageImpl');

export function isPageLike(val: unknown): val is PageImpl {
  return (
    val instanceof PageImpl ||
    (typeof val === 'object' &&
      val !== null &&
      (val as Record<symbol, unknown>)[PAGE_BRAND] === true)
  );
}

export class DialogImpl implements Dialog {
  private readonly controlClient: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly dialogId: string;
  private readonly dialogType: DialogType;
  private readonly dialogMessage: string;
  private readonly defaultVal: string;
  private handled = false;
  private pendingOp: Promise<void> | null = null;

  constructor(
    controlClient: DaemonSocketClient,
    sessionId: string,
    payload: {
      dialog_id: string;
      dialog_type: DialogType;
      message: string;
      default_value?: string | null;
    }
  ) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.dialogId = payload.dialog_id;
    this.dialogType = payload.dialog_type;
    this.dialogMessage = payload.message;
    this.defaultVal = payload.default_value ?? '';
  }

  type(): DialogType {
    return this.dialogType;
  }

  message(): string {
    return this.dialogMessage;
  }

  defaultValue(): string {
    return this.defaultVal;
  }

  isHandled(): boolean {
    return this.handled;
  }

  async waitSettled(): Promise<void> {
    if (this.pendingOp) {
      try {
        await this.pendingOp;
      } catch {
        // Ignore settlement errors
      }
    }
  }

  async accept(promptText?: string): Promise<void> {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient
      .send(this.sessionId, 'resolve_dialog', {
        dialog_id: this.dialogId,
        accept: true,
        prompt_text: promptText,
      })
      .then(() => undefined);
    this.pendingOp = p;
    await p;
  }

  async dismiss(): Promise<void> {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient
      .send(this.sessionId, 'resolve_dialog', {
        dialog_id: this.dialogId,
        accept: false,
      })
      .then(() => undefined);
    this.pendingOp = p;
    await p;
  }
}

export interface PageInitOptions {
  baseURL?: string;
  actionTimeout?: number;
  navigationTimeout?: number;
  settleMode?: string;
  ownsClient?: boolean;
  isPrimary?: boolean;
}

/**
 * The engine reports an uncaught exception as its description: `"TypeError: boom\n    at …"`
 * for an Error, the thrown value otherwise. Rebuilds an Error whose `name` and `message` are
 * the page's own, as Playwright hands to `page.on('pageerror')`.
 */
function pageErrorFrom(description: string): Error {
  const body = description.replace(/^Uncaught (?:\(in promise\) )?/, '');
  const firstLine = body.split('\n', 1)[0];
  const m = /^((?:[A-Za-z_$][\w$]*)?Error): ?(.*)$/.exec(firstLine);
  const err = new Error(m ? m[2] : firstLine);
  if (m) err.name = m[1];
  err.stack = body;
  return err;
}

export class PageImpl implements Page {
  readonly [PAGE_BRAND] = true;
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  readonly baseURL?: string;
  readonly defaultTimeout: number;
  readonly navigationTimeout: number;
  readonly settleMode: string;
  readonly socketPath: string;
  readonly initOptions: PageInitOptions;
  private readonly ownsClient: boolean;
  readonly isPrimary: boolean;
  private currentUrl = 'about:blank';
  private closed = false;
  private browserContext!: BrowserContextImpl;
  private routes: RouteEntry[] = [];
  private routeClient: DaemonSocketClient | null = null;
  private routeLoopActive = false;
  private dialogPollClient: DaemonSocketClient | null = null;
  private dialogControlClient: DaemonSocketClient | null = null;
  private dialogLoopActive = false;
  private dialogEnablePromise: Promise<void> | null = null;
  private dialogWaiters: Array<(dialog: Dialog) => void> = [];
  private popupClient: DaemonSocketClient | null = null;
  private popupLoopActive = false;
  private popupWaiters: Array<(page: Page) => void> = [];
  private listeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private onceListeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private lastWaitResponseSeq = 0;
  private lastWaitRequestSeq = 0;
  private claimedResponseSeqs = new Set<number>();
  private claimedRequestSeqs = new Set<number>();

  readonly keyboard: Keyboard;
  readonly mouse: Mouse;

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
    };
    this.baseURL = options.baseURL;
    this.defaultTimeout = options.actionTimeout ?? 5000;
    this.navigationTimeout = options.navigationTimeout ?? 15000;
    this.settleMode = options.settleMode ?? 'smart';
    this.ownsClient = !!options.ownsClient;
    this.isPrimary = options.isPrimary !== false;

    this.keyboard = {
      press: async (key: string) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'press', {
          key,
          snap: false,
          strict_settle: false,
          timeout_ms: this.defaultTimeout,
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
    };

    this.mouse = {
      move: async (x: number, y: number) => {
        await this.client.send(this.sessionId, 'mouse_move', { x, y });
      },
      click: async (
        x: number,
        y: number,
        opts?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }
      ) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, 'mouse_click_at', {
          x,
          y,
          click_count: opts?.clickCount ?? 1,
          button: opts?.button ?? 'left',
        });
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

  isClosed(): boolean {
    return this.closed;
  }

  async waitDialogReady(): Promise<void> {
    if (this.dialogEnablePromise) {
      await this.dialogEnablePromise;
    }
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
      (this.listeners.get('popup')?.length ?? 0) > 0 ||
      (this.onceListeners.get('popup')?.length ?? 0) > 0 ||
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
        const payload = resp.data?.payload as { session_id?: string } | null | undefined;
        if (payload?.session_id) {
          const child = await this.browserContext.attachChildSession(payload.session_id);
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
    return (
      (this.listeners.get('dialog')?.length ?? 0) > 0 ||
      (this.onceListeners.get('dialog')?.length ?? 0) > 0 ||
      this.dialogWaiters.length > 0
    );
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
        const onceFns = [...(this.onceListeners.get('dialog') ?? [])];
        if (onceFns.length > 0) {
          this.onceListeners.delete('dialog');
        }
        const persistentFns = [...(this.listeners.get('dialog') ?? [])];
        for (const fn of [...onceFns, ...persistentFns]) {
          try {
            await Promise.resolve(fn(dialog));
          } catch {
            // Avoid wedging browser modal if user listener throws
          }
        }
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
  private consoleClient: DaemonSocketClient | null = null;
  private consoleSeq = 0;
  private consoleReady: Promise<void> = Promise.resolve();
  private consolePump: Promise<void> = Promise.resolve();
  private consoleTimer: ReturnType<typeof setInterval> | null = null;
  private consoleFlushing = false;

  private async readConsole(
    feed: DaemonSocketClient
  ): Promise<Array<{ seq: number; kind: { type: string; message?: string; level?: string } }>> {
    const resp = await feed.send(
      this.sessionId,
      'get_console',
      { errors_only: false, clear: false, limit: 1000 },
      { privileged: true }
    );
    const list = (resp.data?.payload ?? []) as Array<{
      seq: number;
      kind: { type: string; message?: string; level?: string };
    }>;
    return [...list].sort((a, b) => a.seq - b.seq);
  }

  private ensureConsoleFeed(): void {
    if (this.consoleClient || this.closed) return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.consoleClient = feed;
    // Only what is logged from now on is delivered: start after what is already recorded.
    this.consoleReady = this.readConsole(feed)
      .then((list) => {
        for (const ev of list) this.consoleSeq = Math.max(this.consoleSeq, ev.seq);
      })
      .catch(() => undefined);
    this.client.setSessionHook(this.sessionId, {
      before: () => this.consoleReady,
      after: () => this.flushConsole(),
    });
    this.consoleTimer = setInterval(() => {
      // Never queue a read behind one that is still running.
      if (!this.consoleFlushing) void this.flushConsole();
    }, 100);
    (this.consoleTimer as { unref?: () => void }).unref?.();
  }

  private flushConsole(): Promise<void> {
    const run = async () => {
      const feed = this.consoleClient;
      if (!feed || this.closed) return;
      this.consoleFlushing = true;
      try {
        await this.consoleReady;
        await this.deliverConsole(feed);
      } finally {
        this.consoleFlushing = false;
      }
    };
    this.consolePump = this.consolePump.then(run, run).catch(() => undefined);
    return this.consolePump;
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
          const message: ConsoleMessage = {
            type: () => type,
            text: () => text,
            args: () => [],
            location: () => ({ url: '', lineNumber: 0, columnNumber: 0 }),
            page: () => this,
          };
          this.emit('console', message);
        } else if (ev.kind.type === 'uncaught_error') {
          this.emit('pageerror', pageErrorFrom(text));
        }
      }
    }
  }

  private hasConsoleListeners(): boolean {
    return ['console', 'pageerror'].some(
      (e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0
    );
  }

  private stopConsoleFeed(): void {
    if (this.consoleTimer) clearInterval(this.consoleTimer);
    this.consoleTimer = null;
    this.client.setSessionHook(this.sessionId, null);
    const feed = this.consoleClient;
    this.consoleClient = null;
    feed?.close();
  }

  private emit(event: string, ...args: unknown[]): void {
    const onceFns = [...(this.onceListeners.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if ((event === 'console' || event === 'pageerror') && !this.hasConsoleListeners()) {
        this.stopConsoleFeed();
      }
    }
    const persistentFns = [...(this.listeners.get(event) ?? [])];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(...args);
      } catch {
        // Listener error ignored
      }
    }
  }

  private async syncTelemetryWatermark(): Promise<void> {
    try {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 200,
      });
      const list = (resp.data?.payload as Array<{ seq?: number }>) ?? [];
      let maxSeq = 0;
      for (const ev of list) {
        if (typeof ev.seq === 'number' && ev.seq > maxSeq) {
          maxSeq = ev.seq;
        }
      }
      this.lastWaitResponseSeq = maxSeq;
      this.lastWaitRequestSeq = maxSeq;
      this.claimedResponseSeqs.clear();
      this.claimedRequestSeqs.clear();
    } catch {
      // Best-effort watermark reset before initial open
    }
  }

  private resolveNavTimeout(override?: number): number {
    const raw = override ?? this.navigationTimeout;
    return raw === 0 ? 300_000 : raw;
  }

  private resolveUrl(target: string): string {
    if (!this.baseURL) return target;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target)) return target;
    return new URL(target, this.baseURL).toString();
  }

  /** Shorthand for `page.locator(selector).fill(value)`. */
  async fill(selector: string, value: string, options?: TimeoutOption): Promise<void> {
    await this.locator(selector).fill(value, options);
  }

  async goto(
    url: string,
    options?: {
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
      timeout?: number;
    }
  ): Promise<Response | null> {
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    const resolved = this.resolveUrl(url);
    // Default ('smart', also used for 'networkidle'): wait for the network and the DOM to go
    // quiet. 'load' / 'domcontentloaded' / 'commit' return at the load event, as Playwright does.
    const waitUntil = options?.waitUntil;
    const resp = await this.client.send(this.sessionId, 'open', {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...(waitUntil === 'load' || waitUntil === 'domcontentloaded' || waitUntil === 'commit'
        ? { wait_until: waitUntil }
        : {}),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    return this.makeDocumentResponse(cap?.http_status);
  }

  async reload(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'reload',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    return this.makeDocumentResponse(cap?.http_status);
  }

  async goBack(options?: TimeoutOption): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'back',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    return null;
  }

  async goForward(options?: TimeoutOption): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'forward',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    return null;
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

  async setViewportSize(size: { width: number; height: number }): Promise<void> {
    await this.client.send(this.sessionId, 'set_viewport', {
      width: size.width,
      height: size.height,
    });
  }

  async evaluate<R, Arg = unknown>(
    fn: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    await this.waitDialogReady();
    const wrapBox = typeof fn === 'function' || arg !== undefined;
    const rawExpr =
      typeof fn === 'function'
        ? `(${normalizeFnSource(fn.toString())})(${arg !== undefined ? JSON.stringify(arg) : ''})`
        : arg !== undefined
          ? `(${fn})(${JSON.stringify(arg)})`
          : fn;
    const expression = wrapBox
      ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: 1 } : { __pr_val: __v }; })()`
      : rawExpr;
    const resp = await this.client.send(this.sessionId, 'eval', { expression });
    try {
      const uResp = await this.client.send(this.sessionId, 'locator_query', {
        query: { query: 'page_url' },
      });
      if (uResp.data?.payload) {
        this.currentUrl = String(uResp.data.payload);
      }
    } catch {
      // Best-effort URL sync after evaluate
    }
    const rawPayload = resp.data?.payload;
    if (wrapBox && rawPayload && typeof rawPayload === 'object') {
      if ('__pr_undef' in (rawPayload as Record<string, unknown>)) {
        return undefined as R;
      }
      if ('__pr_val' in (rawPayload as Record<string, unknown>)) {
        return (rawPayload as { __pr_val: R }).__pr_val;
      }
    }
    return rawPayload as R;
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

  async waitForURL(
    url: string | RegExp | ((url: URL) => boolean),
    options?: TimeoutOption
  ): Promise<void> {
    const timeout = this.resolveNavTimeout(options?.timeout);
    if (typeof url === 'function') {
      const start = Date.now();
      while (Date.now() - start < timeout) {
        const resp = await this.client.send(this.sessionId, 'locator_query', {
          query: { query: 'page_url' },
        });
        const cur = String(resp.data?.payload ?? '');
        this.currentUrl = cur;
        if (url(new URL(cur))) return;
        await this.waitForTimeout(30);
      }
      throw new Error(`waitForURL timed out after ${timeout}ms`);
    }

    const expected =
      url instanceof RegExp
        ? {
            match_kind: 'regex',
            source: url.source,
            flags: url.flags.replace(/g/g, ''),
          }
        : { match_kind: 'regex', source: globToRegex(this.resolveUrl(url)).source, flags: '' };
    await this.client.send(this.sessionId, 'assert_page', {
      assertion: { assert: 'to_have_url', expected },
      negate: false,
      timeout_ms: timeout,
    });
    const resp = await this.client.send(this.sessionId, 'locator_query', {
      query: { query: 'page_url' },
    });
    this.currentUrl = String(resp.data?.payload ?? this.currentUrl);
  }

  async waitForTimeout(timeout: number): Promise<void> {
    await abortableDelay(timeout);
  }

  async waitForLoadState(state: LoadState = 'load', options?: TimeoutOption): Promise<void> {
    await this.waitDialogReady();
    await this.client.send(this.sessionId, 'wait_for_load_state', {
      state,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
    });
  }

  async emulateMedia(options: EmulateMediaOptions = {}): Promise<void> {
    // `null` resets a dimension, an absent key leaves it as it is (Playwright semantics).
    const wire = (v: string | null | undefined) => (v === null ? 'null' : v);
    await this.client.send(this.sessionId, 'emulate_media', {
      media: wire(options.media),
      color_scheme: wire(options.colorScheme),
      reduced_motion: wire(options.reducedMotion),
      forced_colors: wire(options.forcedColors),
    });
  }

  /** Response whose body is fetched from the browser on demand. */
  private makeNetworkResponse(reqUrl: string, status: number, kind: Record<string, unknown>): Response {
    const requestId = typeof kind.request_id === 'string' ? kind.request_id : undefined;
    const preview = kind.body_preview != null ? String(kind.body_preview) : undefined;
    let cached: Promise<Uint8Array> | null = null;
    const body = (): Promise<Uint8Array> => {
      cached ??= (async () => {
        if (requestId) {
          const resp = await this.client.send(this.sessionId, 'response_body', {
            request_id: requestId,
          });
          const payload = resp.data?.payload as { body?: string; base64?: boolean } | undefined;
          return Buffer.from(payload?.body ?? '', payload?.base64 ? 'base64' : 'utf8');
        }
        if (preview !== undefined) return Buffer.from(preview, 'utf8');
        throw new Error(
          `Response body for ${reqUrl} is not available on this engine.`
        );
      })();
      return cached;
    };
    const text = async () => Buffer.from(await body()).toString('utf8');
    return {
      url: () => reqUrl,
      status: () => status,
      ok: () => status === 0 || (status >= 200 && status < 300),
      headers: () => ({}),
      body,
      text,
      json: async () => JSON.parse(await text()),
    };
  }

  /** Response describing the main document after a navigation, or `null` for non-HTTP documents. */
  private makeDocumentResponse(reported: number | undefined): Response | null {
    const url = this.currentUrl;
    // An HTTP document always has a response, also when the engine could not read its status
    // in time: report 200 then, as before, rather than hand back `null`.
    if (typeof reported !== 'number' && !/^https?:/i.test(url)) return null;
    const status = typeof reported === 'number' ? reported : 200;
    const text = () => this.content();
    return {
      url: () => url,
      status: () => status,
      ok: () => status >= 200 && status < 300,
      headers: () => ({}),
      body: async () => Buffer.from(await text(), 'utf8'),
      text,
      // A JSON document is shown by the browser inside its own markup: parse what it shows.
      json: async () => {
        const html = await text();
        try {
          return JSON.parse(html);
        } catch {
          return JSON.parse(await this.evaluate(() => document.documentElement.innerText));
        }
      },
    };
  }

  async waitForResponse(
    predicate: string | RegExp | ((res: Response) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Response> {
    const timeout = options?.timeout ?? 15000;
    const startSeq = this.lastWaitResponseSeq;
    const start = Date.now();
    while (Date.now() - start < timeout) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 200,
      });
      const list =
        (resp.data?.payload as Array<{ seq?: number; kind: Record<string, unknown> }>) ?? [];
      for (let i = 0; i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === 'number' ? ev.seq : 0;
        if (seq <= startSeq || this.claimedResponseSeqs.has(seq)) continue;
        const k = ev.kind;
        if (k.type !== 'http_request' && k.type !== 'http_failure') continue;
        const reqUrl = String(k.url ?? '');
        if (!reqUrl) continue;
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
    throw new Error(`waitForResponse timed out after ${timeout}ms`);
  }

  async waitForRequest(
    predicate: string | RegExp | ((req: Request) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Request> {
    const timeout = options?.timeout ?? 15000;
    const startSeq = this.lastWaitRequestSeq;
    const start = Date.now();
    while (Date.now() - start < timeout) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 200,
      });
      const list =
        (resp.data?.payload as Array<{ seq?: number; kind: Record<string, unknown> }>) ?? [];
      for (let i = 0; i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === 'number' ? ev.seq : 0;
        if (seq <= startSeq || this.claimedRequestSeqs.has(seq)) continue;
        const k = ev.kind;
        if (
          k.type !== 'http_request' &&
          k.type !== 'http_failure' &&
          k.type !== 'request_failed'
        ) {
          continue;
        }
        const reqUrl = String(k.url ?? '');
        if (!reqUrl) continue;
        const method = String(k.method ?? 'GET');
        const reqObj: Request = {
          url: () => reqUrl,
          method: () => method,
          headers: () => ({}),
          postData: () => null,
          postDataJSON: () => null,
          resourceType: () => 'fetch',
        };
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
    throw new Error(`waitForRequest timed out after ${timeout}ms`);
  }

  async route(
    url: string | RegExp,
    handler: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void> {
    this.routes.push({
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler,
    });
    await this.syncFetchPatterns();
  }

  async unroute(url: string | RegExp): Promise<void> {
    this.routes = this.routes.filter((r) => String(r.matcher) !== String(url));
    await this.syncFetchPatterns();
  }

  private async syncFetchPatterns(): Promise<void> {
    if (!this.routeClient) {
      this.routeClient = new DaemonSocketClient(this.socketPath);
    }
    const patterns = Array.from(new Set(this.routes.map((r) => r.cdpPattern)));
    await this.routeClient.send(this.sessionId, 'set_network_routes', { patterns });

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

        let resolved = false;
        const reqObj: Request = {
          url: () => payload.url,
          method: () => payload.method,
          headers: () => payload.headers ?? {},
          postData: () => payload.post_data ?? null,
          postDataJSON: () => (payload.post_data ? JSON.parse(payload.post_data) : null),
          resourceType: () => payload.resource_type,
        };

        const routeObj: Route = {
          request: () => reqObj,
          fulfill: async (opts?: RouteFulfillOptions) => {
            if (resolved) return;
            resolved = true;
            const headers: Record<string, string> = { ...(opts?.headers ?? {}) };
            let bodyBase64 = '';
            if (opts?.json !== undefined) {
              const jsonText = JSON.stringify(opts.json);
              if (!headers['content-type'] && !headers['Content-Type']) {
                headers['content-type'] = 'application/json';
              }
              bodyBase64 = Buffer.from(jsonText, 'utf8').toString('base64');
            } else if (opts?.body !== undefined) {
              if (opts.contentType && !headers['content-type'] && !headers['Content-Type']) {
                headers['content-type'] = opts.contentType;
              }
              bodyBase64 =
                opts.body instanceof Uint8Array
                  ? Buffer.from(opts.body).toString('base64')
                  : Buffer.from(opts.body, 'utf8').toString('base64');
            }
            await routeClient.send(this.sessionId, 'resolve_route_intercept', {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: 'fulfill',
                status: opts?.status ?? 200,
                headers,
                body_base64: bodyBase64,
              },
            });
          },
          abort: async (errorCode?: string) => {
            if (resolved) return;
            resolved = true;
            await routeClient.send(this.sessionId, 'resolve_route_intercept', {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: 'abort',
                error_reason: errorCode ?? 'Failed',
              },
            });
          },
          continue: async (opts) => {
            if (resolved) return;
            resolved = true;
            const postDataBase64 =
              opts?.postData !== undefined
                ? opts.postData instanceof Uint8Array
                  ? Buffer.from(opts.postData).toString('base64')
                  : Buffer.from(opts.postData, 'utf8').toString('base64')
                : undefined;
            await routeClient.send(this.sessionId, 'resolve_route_intercept', {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: 'continue',
                url: opts?.url,
                method: opts?.method,
                headers: opts?.headers,
                post_data_base64: postDataBase64,
              },
            });
          },
        };

        void (async () => {
          try {
            const matching = this.routes.filter((r) => matchesUrlPattern(payload.url, r.matcher));
            const handler = matching.at(-1)?.handler;
            if (handler) {
              await handler(routeObj, reqObj);
            }
            if (!resolved) {
              await routeObj.continue();
            }
          } catch {
            if (!resolved) {
              try {
                await routeObj.continue();
              } catch {
                // Ignore cleanup failure when session or socket is closing
              }
            }
          }
        })();
      } catch {
        break;
      }
    }
  }

  async cleanup(): Promise<void> {
    this.routeLoopActive = false;
    this.dialogLoopActive = false;
    this.popupLoopActive = false;
    this.dialogEnablePromise = null;
    this.dialogWaiters = [];
    this.popupWaiters = [];
    const rc = this.routeClient;
    this.routeClient = null;
    if (rc) {
      try {
        await Promise.race([
          rc.send(this.sessionId, 'set_network_routes', { patterns: [] }),
          new Promise<void>((resolve) => setTimeout(resolve, 500)),
        ]);
      } catch {
        // Ignore cleanup failure when session is ending
      } finally {
        rc.close();
      }
    }
    const dc = this.dialogControlClient;
    this.dialogControlClient = null;
    if (dc) {
      try {
        await Promise.race([
          dc.send(this.sessionId, 'set_dialog_interception', { enabled: false }),
          new Promise<void>((resolve) => setTimeout(resolve, 500)),
        ]);
      } catch {
        // Ignore cleanup failure when session is ending
      } finally {
        dc.close();
      }
    }
    const dp = this.dialogPollClient;
    this.dialogPollClient = null;
    dp?.close();
    this.stopConsoleFeed();
    const pc = this.popupClient;
    this.popupClient = null;
    pc?.close();
    if (this.ownsClient) {
      this.client.close();
    }
  }

  markClosed(): void {
    if (this.closed) return;
    this.closed = true;
    this.stopConsoleFeed();
    this.browserContext?.unregisterPage(this);
    this.emit('close');
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    this.browserContext?.unregisterPage(this);
    await this.cleanup();
    if (!this.isPrimary) {
      const closeClient = new DaemonSocketClient(this.socketPath);
      try {
        await Promise.race([
          closeClient.send('default', 'close_session', {
            target_session: this.sessionId,
            all: false,
          }),
          new Promise<void>((resolve) => setTimeout(resolve, 500)),
        ]);
      } catch {
        // Best-effort close of child tab session
      } finally {
        closeClient.close();
      }
    }
    this.emit('close');
  }

  async screenshot(options?: ScreenshotOptions): Promise<Uint8Array> {
    const resp = await this.client.send(this.sessionId, 'locator_query', {
      query: { query: 'screenshot', full_page: !!options?.fullPage },
    });
    const res = resp.data?.payload as { base64: string };
    const bytes = new Uint8Array(Buffer.from(res.base64, 'base64'));
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, bytes);
    }
    return bytes;
  }

  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  on(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  on(event: string, listener: (...args: unknown[]) => void): void;
  on(event: string, listener: (...args: any[]) => unknown): void {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === 'dialog') {
      void this.ensureDialogLoop();
    } else if (event === 'popup') {
      this.ensurePopupLoop();
    } else if (event === 'console' || event === 'pageerror') {
      this.ensureConsoleFeed();
    }
  }

  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  once(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  once(event: string, listener: (...args: unknown[]) => void): void;
  once(event: string, listener: (...args: any[]) => unknown): void {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === 'dialog') {
      void this.ensureDialogLoop();
    } else if (event === 'popup') {
      this.ensurePopupLoop();
    } else if (event === 'console' || event === 'pageerror') {
      this.ensureConsoleFeed();
    }
  }

  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  off(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  off(event: string, listener: (...args: unknown[]) => void): void;
  off(event: string, listener: (...args: any[]) => unknown): void {
    const list = this.listeners.get(event);
    if (list) {
      this.listeners.set(
        event,
        list.filter((fn) => fn !== listener)
      );
    }
    const onceList = this.onceListeners.get(event);
    if (onceList) {
      this.onceListeners.set(
        event,
        onceList.filter((fn) => fn !== listener)
      );
    }
    if ((event === 'console' || event === 'pageerror') && !this.hasConsoleListeners()) {
      this.stopConsoleFeed();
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

  waitForEvent(event: 'popup', options?: TimeoutOption): Promise<Page>;
  waitForEvent(event: 'dialog', options?: TimeoutOption): Promise<Dialog>;
  waitForEvent(event: string, options?: TimeoutOption): Promise<unknown>;
  async waitForEvent(event: string, options?: TimeoutOption): Promise<any> {
    const timeout = options?.timeout ?? this.defaultTimeout;
    if (event === 'dialog') {
      await this.ensureDialogLoop();
      return await raceTestAbort(new Promise<Dialog>((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
          if (settled) return;
          settled = true;
          this.dialogWaiters = this.dialogWaiters.filter((w) => w !== waiter);
          reject(new Error(`waitForEvent('dialog') timed out after ${timeout}ms`));
        }, timeout);
        const waiter = (dialog: Dialog) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(dialog);
        };
        this.dialogWaiters.push(waiter);
      }));
    }

    if (event === 'popup') {
      this.ensurePopupLoop();
      return await raceTestAbort(new Promise<Page>((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
          if (settled) return;
          settled = true;
          this.popupWaiters = this.popupWaiters.filter((w) => w !== waiter);
          reject(new Error(`waitForEvent('popup') timed out after ${timeout}ms`));
        }, timeout);
        const waiter = (popupPage: Page) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(popupPage);
        };
        this.popupWaiters.push(waiter);
      }));
    }

    return await raceTestAbort(new Promise<unknown>((resolve, reject) => {
      let settled = false;
      const handler = (...args: unknown[]) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(args.length <= 1 ? args[0] : args);
      };
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        this.off(event, handler);
        reject(new Error(`waitForEvent('${event}') timed out after ${timeout}ms`));
      }, timeout);
      this.once(event, handler);
    }));
  }

  private rootLocator(): LocatorImpl {
    return new LocatorImpl(
      this.client,
      this.sessionId,
      [],
      this.defaultTimeout,
      this.settleMode,
      () => this.waitDialogReady(),
      (u) => {
        this.currentUrl = u;
      }
    );
  }

  frameLocator(selector: string): FrameLocator {
    return new FrameLocatorImpl(this.locator(selector) as LocatorImpl);
  }

  async dragAndDrop(
    source: string,
    target: string,
    options?: ForceTimeoutOptions
  ): Promise<void> {
    await this.locator(source).dragTo(this.locator(target), options);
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

export class BrowserContextImpl implements BrowserContext {
  /** Set by the runner right after the context is created. */
  request!: APIRequestContext;
  private primaryPage: PageImpl;
  private openPages: PageImpl[];
  private pageWaiters: Array<(page: Page) => void> = [];

  constructor(page: PageImpl) {
    this.primaryPage = page;
    this.openPages = [page];
    page.setBrowserContext(this);
  }

  async attachChildSession(sessionId: string): Promise<PageImpl> {
    const existing = this.openPages.find((p) => p.sessionId === sessionId);
    if (existing) {
      return existing;
    }
    const childClient = new DaemonSocketClient(this.primaryPage.socketPath);
    const child = new PageImpl(childClient, this.primaryPage.socketPath, sessionId, {
      ...this.primaryPage.initOptions,
      ownsClient: true,
      isPrimary: false,
    });
    child.setBrowserContext(this);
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
    this.openPages.push(child);
    const waiters = [...this.pageWaiters];
    this.pageWaiters = [];
    for (const waiter of waiters) {
      waiter(child);
    }
    return child;
  }

  hasPageWaiters(): boolean {
    return this.pageWaiters.length > 0;
  }

  unregisterPage(page: PageImpl): void {
    this.openPages = this.openPages.filter((p) => p !== page);
  }

  async newPage(): Promise<Page> {
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_new_page'
    );
    const payload = resp.data?.payload as { session_id?: string } | undefined;
    if (!payload?.session_id) {
      throw new Error('context_new_page did not return a child session_id');
    }
    const child = await this.attachChildSession(payload.session_id);
    if (this.hasPageWaiters()) {
      child.ensurePopupLoop();
    }
    return child;
  }

  pages(): Page[] {
    return this.openPages.filter((p) => !p.isClosed());
  }

  async waitForEvent(event: 'page', options?: TimeoutOption): Promise<Page> {
    if (event !== 'page') {
      throw new Error(`Unsupported context event '${event}'`);
    }
    const timeout = options?.timeout ?? this.primaryPage.defaultTimeout;
    return await raceTestAbort(new Promise<Page>((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        this.pageWaiters = this.pageWaiters.filter((w) => w !== waiter);
        reject(new Error(`context.waitForEvent('page') timed out after ${timeout}ms`));
      }, timeout);
      const waiter = (page: Page) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(page);
      };
      this.pageWaiters.push(waiter);
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          p.ensurePopupLoop();
        }
      }
    }));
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
    const urlList = urls === undefined ? [] : Array.isArray(urls) ? urls : [urls];
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_get_cookies',
      { urls: urlList }
    );
    return this.normalizeCookies(resp.data?.payload);
  }

  async addCookies(cookies: AddCookieInput[]): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_add_cookies', {
      cookies,
    });
  }

  async clearCookies(): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_clear_cookies');
  }

  async addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void> {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_add_init_script',
      {
        script: resolved,
        page_only: false,
      }
    );
  }

  async storageState(options?: { path?: string }): Promise<StorageState> {
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_storage_state'
    );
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
      await fs.writeFile(options.path, JSON.stringify(state, null, 2));
    }
    return state;
  }

  async close(): Promise<void> {
    this.pageWaiters = [];
    const children = this.openPages.filter((p) => p !== this.primaryPage);
    for (const child of children) {
      await child.close();
    }
    await this.primaryPage.cleanup();
    this.primaryPage.markClosed();
  }
}

export class APIRequestContextImpl implements APIRequestContext {
  private baseURL?: string;
  private extraHeaders: Record<string, string>;

  constructor(baseURL?: string, extraHeaders?: Record<string, string>) {
    this.baseURL = baseURL;
    this.extraHeaders = extraHeaders ?? {};
  }

  async get(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'GET' });
  }

  async post(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'POST' });
  }

  async put(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'PUT' });
  }

  async patch(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'PATCH' });
  }

  async delete(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'DELETE' });
  }

  async fetch(
    url: string,
    options?: APIRequestOptions & { method?: string }
  ): Promise<APIResponse> {
    const resolved = this.baseURL ? new URL(url, this.baseURL).toString() : url;
    const u = new URL(resolved);
    if (options?.params) {
      for (const [k, v] of Object.entries(options.params)) {
        u.searchParams.set(k, String(v));
      }
    }
    const headers: Record<string, string> = {
      ...this.extraHeaders,
      ...(options?.headers ?? {}),
    };
    let body: string | undefined;
    if (options?.data !== undefined) {
      if (typeof options.data === 'string') {
        body = options.data;
      } else {
        body = JSON.stringify(options.data);
        if (!headers['content-type'] && !headers['Content-Type']) {
          headers['content-type'] = 'application/json';
        }
      }
    }
    // `maxRedirects: 0` returns the 3xx response itself; `N` follows at most N redirects and
    // throws beyond that; left out, redirects are followed (the runtime's own limit applies).
    const limit = options?.maxRedirects;
    let res: globalThis.Response;
    if (limit === undefined) {
      res = await globalThis.fetch(u.toString(), { method: options?.method ?? 'GET', headers, body });
    } else {
      let target = u.toString();
      let method = options?.method ?? 'GET';
      let payload = body;
      for (let hops = 0; ; hops++) {
        res = await globalThis.fetch(target, { redirect: 'manual', method, headers, body: payload });
        const location = res.headers.get('location');
        if (limit === 0 || res.status < 300 || res.status >= 400 || !location) break;
        if (hops >= limit) throw new Error(`Max redirect count of ${limit} exceeded`);
        const next = new URL(location, target);
        // As `fetch` does on its own: credentials are not forwarded to another origin.
        if (next.origin !== new URL(target).origin) {
          for (const name of Object.keys(headers)) {
            if (/^(authorization|cookie|proxy-authorization)$/i.test(name)) delete headers[name];
          }
        }
        target = next.toString();
        // As browsers do: 303, and 301/302 after a POST, continue as GET without a body.
        if (res.status === 303 || ((res.status === 301 || res.status === 302) && method === 'POST')) {
          method = 'GET';
          payload = undefined;
        }
      }
    }
    const textBody = await res.text();
    const hdrObj: Record<string, string> = {};
    res.headers.forEach((val, key) => {
      hdrObj[key] = val;
    });
    return {
      status: () => res.status,
      ok: () => res.ok,
      url: () => res.url,
      headers: () => hdrObj,
      text: async () => textBody,
      json: async () => JSON.parse(textBody),
    };
  }
}
