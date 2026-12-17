import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import https from 'node:https';
import path from 'node:path';
import zlib from 'node:zlib';
import { CDPSessionImpl } from './cdpSession.ts';
import { ClockImpl } from './clock.ts';
import { DownloadFeed } from './download.ts';
import { CookieJar } from './cookieJar.ts';
import { HarRecorder, HarRouter } from './har.ts';
import { TracingImpl } from './tracing.ts';
import {
  containsJSHandle,
  dollarEvalOnHost,
  doubleDollarEvalOnHost,
  evalHandleOnHost,
  evalWithHandlesOnHost,
  queryHandleOnHost,
  queryHandlesOnHost,
  RemoteJSHandleImpl,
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
  isTestAbortedError,
  onPageUrl,
  raceTestAbort,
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
import {
  WS_ROUTE_BINDING_NAME,
  WS_ROUTE_INIT_SCRIPT,
  WsRouteManager,
  type WsRouteEntry,
} from './ws_route.ts';
import type {
  AddCookieInput,
  AddLocatorHandlerOptions,
  AddScriptTagOptions,
  AddStyleTagOptions,
  APIRequestContext,
  APIRequestNewContextOptions,
  APIRequestOptions,
  APIResponse,
  ClickOptions,
  Clock,
  Frame,
  AriaRole,
  BindingSource,
  BrowserContext,
  ByRoleOptions,
  CDPSession,
  Cookie,
  ConsoleMessage,
  Dialog,
  Download,
  DialogType,
  ElementHandle,
  EmulateMediaOptions,
  EngineName,
  ExposeBindingOptions,
  FileChooser,
  FilePayload,
  ForceTimeoutOptions,
  FrameLocator,
  Geolocation,
  HoverOptions,
  JSHandle,
  Keyboard,
  LoadState,
  Locator,
  LocatorFilterOptions,
  Mouse,
  Page,
  PdfOptions,
  PressOptions,
  RecordHarOptions,
  Request,
  Response,
  Route,
  RouteFromHAROptions,
  RouteFulfillOptions,
  ScreenshotOptions,
  SelectOptionInput,
  BinaryBuffer,
  StorageState,
  StorageStateOptions,
  TimeoutOption,
  Touchscreen,
  Tracing,
  Video,
  ViewportSize,
  WaitForEventOptions,
  WaitForFunctionOptions,
  WaitForSelectorOptions,
  WebSocketRoute,
  Worker,
} from './types.ts';

/** Header helpers shared by requests and responses (names are case-insensitive). */
function headerHelpers(headers: () => Record<string, string>) {
  const array = () => {
    const out: Array<{ name: string; value: string }> = [];
    for (const [name, value] of Object.entries(headers())) {
      // CDP joins multiple Set-Cookie response headers with '\n'; split them so
      // `headerValues('set-cookie')` and `headersArray()` return each cookie separately (#204).
      if (name.toLowerCase() === 'set-cookie' && value.includes('\n')) {
        for (const part of value.split('\n')) {
          if (part.length > 0) out.push({ name, value: part });
        }
      } else {
        out.push({ name, value });
      }
    }
    return out;
  };
  const values = (name: string) =>
    array()
      .filter((h) => h.name.toLowerCase() === name.toLowerCase())
      .map((h) => h.value);
  return {
    allHeaders: async () =>
      Object.fromEntries(Object.entries(headers()).map(([k, v]) => [k.toLowerCase(), v])),
    headersArray: async () => array(),
    headerValue: async (name: string) => {
      const found = values(name);
      if (!found.length) return null;
      return found.join(name.toLowerCase() === 'set-cookie' ? '\n' : ', ');
    },
    headerValues: async (name: string) => values(name),
  };
}

/** Headers reported by the engine (absent when it does not expose them). */
function headerRecord(raw: unknown): Record<string, string> {
  if (!raw || typeof raw !== 'object') return {};
  return Object.fromEntries(
    Object.entries(raw as Record<string, unknown>).map(([k, v]) => [k.toLowerCase(), String(v)])
  );
}

/** A `Request` from its parts; `response()` defaults to `null`. */
function makeRequest(parts: {
  url: () => string;
  method: () => string;
  headers: () => Record<string, string>;
  postData: () => string | null;
  resourceType: () => string;
  isNavigationRequest?: () => boolean;
  response?: () => Promise<Response | null>;
  failure?: () => { errorText: string } | null;
}): Request {
  return {
    url: parts.url,
    method: parts.method,
    headers: parts.headers,
    ...headerHelpers(parts.headers),
    postData: parts.postData,
    postDataJSON: () => {
      const data = parts.postData();
      if (data === null) return null;
      try {
        return JSON.parse(data);
      } catch {
        return Object.fromEntries(new URLSearchParams(data));
      }
    },
    resourceType: parts.resourceType,
    isNavigationRequest:
      parts.isNavigationRequest ?? (() => parts.resourceType().toLowerCase() === 'document'),
    response: parts.response ?? (async () => null),
    failure: parts.failure ?? (() => null),
  };
}

/** Playwright's `route.abort()` codes, as the engines name them. */
const ABORT_REASONS: Record<string, string> = {
  aborted: 'Aborted',
  accessdenied: 'AccessDenied',
  addressunreachable: 'AddressUnreachable',
  blockedbyclient: 'BlockedByClient',
  blockedbyresponse: 'BlockedByResponse',
  connectionaborted: 'ConnectionAborted',
  connectionclosed: 'ConnectionClosed',
  connectionfailed: 'ConnectionFailed',
  connectionrefused: 'ConnectionRefused',
  connectionreset: 'ConnectionReset',
  internetdisconnected: 'InternetDisconnected',
  namenotresolved: 'NameNotResolved',
  timedout: 'TimedOut',
  failed: 'Failed',
};

function abortReason(errorCode: string | undefined): string {
  const reason = ABORT_REASONS[(errorCode ?? 'failed').toLowerCase()];
  if (!reason) throw new Error(`Invalid error code: ${errorCode}`);
  return reason;
}

interface RouteEntry {
  matcher: UrlMatcher;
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

function matchesUrlPattern(url: string, pattern: UrlMatcher): boolean {
  if (typeof pattern === 'function') return safeUrlPredicate(url, pattern);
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

/** A RegExp or a predicate intercepts everything; the handler chain filters in JS. */
function toCdpFetchPattern(pattern: UrlMatcher): string {
  if (typeof pattern !== 'string') return '*';
  const normalized = pattern.replace(/\*\*\//g, '*');
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(normalized)) {
    return normalized;
  }
  if (normalized.startsWith('/')) {
    return `*://*${normalized}*`;
  }
  return `*${normalized}*`;
}

/** As Playwright's `unroute`: a RegExp by its source and flags, a glob or predicate by equality. */
function sameUrlMatcher(a: UrlMatcher, b: UrlMatcher): boolean {
  if (a instanceof RegExp && b instanceof RegExp) return a.source === b.source && a.flags === b.flags;
  return a === b;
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
    return `(${normalizeFnSource(script.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''});`;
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

function isNavInterruptedError(err: unknown): boolean {
  if (!(err instanceof Error)) return false;
  const msg = err.message;
  return (
    msg.includes('Execution context was destroyed') ||
    msg.includes('Cannot find context') ||
    msg.includes('Inspected target navigated or closed') ||
    msg.includes('navigation committed during JS evaluation') ||
    msg.includes('WebContent process terminated')
  );
}

type EvaluateHost = {
  evaluate<R, Arg = unknown>(
    fn: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
};

export class JSHandleImpl<T = unknown> extends RemoteJSHandleImpl<T> {
  constructor(page: EvaluateHost, value: T, unserializable = false, preview?: string) {
    super({
      fallbackPage: page,
      handleId: null,
      localValue: value,
      localUnserializable: unserializable,
      preview,
    });
  }
}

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

function guessFileMimeType(name: string): string {
  const ext = path.extname(name).toLowerCase();
  switch (ext) {
    case '.txt':
      return 'text/plain';
    case '.html':
    case '.htm':
      return 'text/html';
    case '.css':
      return 'text/css';
    case '.js':
    case '.mjs':
      return 'application/javascript';
    case '.json':
      return 'application/json';
    case '.png':
      return 'image/png';
    case '.jpg':
    case '.jpeg':
      return 'image/jpeg';
    case '.gif':
      return 'image/gif';
    case '.svg':
      return 'image/svg+xml';
    case '.pdf':
      return 'application/pdf';
    case '.csv':
      return 'text/csv';
    case '.xml':
      return 'application/xml';
    default:
      return 'application/octet-stream';
  }
}

class FileChooserImpl implements FileChooser {
  private readonly controlClient: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly pageRef: PageImpl;
  private readonly chooserId: string;
  private readonly multiple: boolean;
  private readonly selector: string | null;

  constructor(
    controlClient: DaemonSocketClient,
    sessionId: string,
    pageRef: PageImpl,
    payload: {
      chooser_id: string;
      is_multiple: boolean;
      selector?: string | null;
    }
  ) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.pageRef = pageRef;
    this.chooserId = payload.chooser_id;
    this.multiple = !!payload.is_multiple;
    this.selector = payload.selector ?? null;
  }

  page(): Page {
    return this.pageRef;
  }

  element(): Locator {
    return this.selector
      ? this.pageRef.locator(this.selector)
      : this.pageRef.locator('input[type="file"]').first();
  }

  isMultiple(): boolean {
    return this.multiple;
  }

  async setFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    _options?: TimeoutOption
  ): Promise<void> {
    const list = Array.isArray(files) ? files : [files];
    if (!this.multiple && list.length > 1) {
      throw new Error('Non-multiple file input can only accept single file');
    }
    const hasPaths = list.some((f) => typeof f === 'string');
    if (hasPaths && !list.every((f) => typeof f === 'string')) {
      throw new Error('File paths cannot be mixed with buffers');
    }
    if (!hasPaths && list.length > 0) {
      const payloads = (list as FilePayload[]).map((f) => {
        if (!f || typeof f !== 'object' || typeof f.name !== 'string' || f.buffer === undefined) {
          throw new Error('setFiles expects file paths or { name, mimeType, buffer } objects');
        }
        return {
          name: f.name,
          mime_type: f.mimeType || guessFileMimeType(f.name),
          base64: Buffer.from(f.buffer).toString('base64'),
        };
      });
      await this.controlClient.send(this.sessionId, 'resolve_file_chooser', {
        chooser_id: this.chooserId,
        files: [],
        payloads,
      });
      return;
    }
    const resolvedPaths = (list as string[]).map((f) => {
      if (typeof f !== 'string' || !f.trim()) {
        throw new Error('setFiles requires non-empty file path string(s)');
      }
      return path.resolve(f);
    });
    await this.controlClient.send(this.sessionId, 'resolve_file_chooser', {
      chooser_id: this.chooserId,
      files: resolvedPaths,
      payloads: [],
    });
  }
}

class WorkerImpl implements Worker {
  readonly workerId: string;
  private readonly workerUrl: string;
  private readonly client: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly defaultTimeout: () => number;
  private readonly onListen?: () => void;
  private closed = false;
  private listeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private onceListeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();

  constructor(
    client: DaemonSocketClient,
    sessionId: string,
    workerId: string,
    url: string,
    defaultTimeout: () => number,
    onListen?: () => void
  ) {
    this.client = client;
    this.sessionId = sessionId;
    this.workerId = workerId;
    this.workerUrl = url;
    this.defaultTimeout = defaultTimeout;
    this.onListen = onListen;
  }

  hasCloseListeners(): boolean {
    return (
      !this.closed &&
      ((this.listeners.get('close')?.length ?? 0) > 0 ||
        (this.onceListeners.get('close')?.length ?? 0) > 0)
    );
  }

  url(): string {
    return this.workerUrl;
  }

  async evaluate<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    if (this.closed) {
      throw new Error('worker.evaluate: Worker has been closed');
    }
    const wrapBox = typeof pageFunction === 'function';
    const rawExpr =
      typeof pageFunction === 'function'
        ? `(${normalizeFnSource(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${pageFunction})(${serializeEvaluateArg(arg)})`
          : pageFunction;
    const expression = wrapBox
      ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()`
      : rawExpr;
    const resp = await this.client.send(this.sessionId, 'eval_in_worker', {
      worker_id: this.workerId,
      expression,
      await_promise: true,
    });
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

  async evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    const val = await this.evaluate<Awaited<R>, Arg>(pageFunction as any, arg);
    return new JSHandleImpl<Awaited<R>>(this, val);
  }

  on(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  on(event: string, listener: (...args: any[]) => unknown): this {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === 'close' && !this.closed) this.onListen?.();
    return this;
  }

  once(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  once(event: string, listener: (...args: any[]) => unknown): this {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === 'close' && !this.closed) this.onListen?.();
    return this;
  }

  off(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  off(event: string, listener: (...args: any[]) => unknown): this {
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
    return this;
  }

  waitForEvent(event: 'close', optionsOrPredicate?: WaitForEventOptions<Worker>): Promise<Worker>;
  waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<unknown>): Promise<unknown>;
  async waitForEvent(
    event: string,
    optionsOrPredicate?: WaitForEventOptions<any>
  ): Promise<any> {
    if (event === 'close' && this.closed) {
      return this;
    }
    const predicate =
      typeof optionsOrPredicate === 'function'
        ? optionsOrPredicate
        : optionsOrPredicate?.predicate;
    const rawTimeout =
      typeof optionsOrPredicate === 'function' ? undefined : optionsOrPredicate?.timeout;
    const timeout = rawTimeout ?? this.defaultTimeout();
    return await raceTestAbort(
      new Promise<unknown>((resolve, reject) => {
        let settled = false;
        const finish = (val: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          this.off(event, handler);
          resolve(val);
        };
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          this.off(event, handler);
          reject(err);
        };
        const handler = (...args: unknown[]) => {
          const val = args.length <= 1 ? args[0] : args;
          if (!predicate) {
            finish(val);
            return;
          }
          Promise.resolve(predicate(val))
            .then((matched) => {
              if (matched) finish(val);
            })
            .catch((err) => fail(err));
        };
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                fail(new Error(`worker.waitForEvent('${event}') timed out after ${timeout}ms`));
              }, timeout);
        this.on(event, handler);
      })
    );
  }

  markClosed(): void {
    if (this.closed) return;
    this.closed = true;
    const onceFns = [...(this.onceListeners.get('close') ?? [])];
    if (onceFns.length > 0) this.onceListeners.delete('close');
    const persistentFns = [...(this.listeners.get('close') ?? [])];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(this);
      } catch {
        // Ignore listener error
      }
    }
  }
}

export class VideoImpl implements Video {
  private finalizedPath: string | null = null;
  private deleted = false;
  private resolveFinalized!: (p: string) => void;
  private rejectFinalized!: (err: Error) => void;
  private readonly finalizedPromise: Promise<string>;
  readonly targetPath: string;

  constructor(targetPath: string) {
    this.targetPath = path.resolve(targetPath);
    this.finalizedPromise = new Promise<string>((resolve, reject) => {
      this.resolveFinalized = resolve;
      this.rejectFinalized = reject;
    });
    this.finalizedPromise.catch(() => {});
  }

  markFinalized(actualPath: string): void {
    if (this.finalizedPath !== null) return;
    this.finalizedPath = path.resolve(actualPath);
    this.resolveFinalized(this.finalizedPath);
  }

  markFailed(err: Error): void {
    if (this.finalizedPath !== null) return;
    this.rejectFinalized(err);
  }

  isFinalized(): boolean {
    return this.finalizedPath !== null;
  }

  async path(): Promise<string> {
    return this.finalizedPath ?? this.targetPath;
  }

  async saveAs(targetPath: string): Promise<void> {
    const src = await this.finalizedPromise;
    const dest = path.resolve(targetPath);
    await fs.mkdir(path.dirname(dest), { recursive: true });
    await fs.copyFile(src, dest);
  }

  async delete(): Promise<void> {
    const src = await this.finalizedPromise;
    if (this.deleted) return;
    this.deleted = true;
    try {
      await fs.unlink(src);
    } catch (err) {
      if ((err as NodeJS.ErrnoException)?.code !== 'ENOENT') {
        throw err;
      }
    }
  }
}

export interface PageInitOptions {
  baseURL?: string;
  actionTimeout?: number;
  navigationTimeout?: number;
  settleMode?: string;
  ownsClient?: boolean;
  isPrimary?: boolean;
  /** The viewport the daemon reported for the session. */
  viewport?: ViewportSize | null;
  /** The page that opened this popup, if any. */
  opener?: PageImpl | null;
  /** Target `.webm` video file path when video recording is active for this page. */
  videoPath?: string | null;
  /** Per-action slowMo delay in milliseconds (`launchOptions.slowMo`). */
  slowMo?: number;
}

/** The `{ width, height }` of a viewport the daemon reports, or `null` when there is none. */
export function viewportOf(raw: unknown): ViewportSize | null {
  const vp = raw as { width?: unknown; height?: unknown } | null | undefined;
  return typeof vp?.width === 'number' && typeof vp.height === 'number'
    ? { width: vp.width, height: vp.height }
    : null;
}

/**
 * The engine reports an uncaught exception as its description: `"TypeError: boom\n    at …"`
 * for an Error, the thrown value otherwise. Rebuilds an Error whose `name` and `message` are
 * the page's own, as Playwright hands to `page.on('pageerror')`.
 */
function pageErrorFrom(description: string): Error {
  const body = description.replace(/^Uncaught (?:\(in promise\) )?/, '');
  const lines = body.split('\n');
  const stackStart = lines.findIndex((line, idx) => idx > 0 && /^\s+at\s/.test(line));
  const messageBlock = stackStart > 0 ? lines.slice(0, stackStart).join('\n') : body;
  const m = /^((?:[A-Za-z_$][\w$]*)?Error): ?([\s\S]*)$/.exec(messageBlock);
  const err = new Error(m ? m[2] : messageBlock);
  if (m) err.name = m[1];
  err.stack = body;
  return err;
}

const DEFAULT_ACTION_TIMEOUT_MS = 5000;
const DEFAULT_NAVIGATION_TIMEOUT_MS = 15000;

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
  private wsRouteInstalled = false;
  private bindingLoopActive = false;
  private workerClient: DaemonSocketClient | null = null;
  private knownWorkers: Map<string, WorkerImpl> = new Map();
  private workerTimer: ReturnType<typeof setInterval> | null = null;
  private workerFlushing = false;
  private readonly openerPage: PageImpl | null = null;
  private popupClient: DaemonSocketClient | null = null;
  private popupLoopActive = false;
  private popupWaiters: Array<(page: Page) => void> = [];
  private listeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private onceListeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private locatorHandlers: LocatorHandlerEntry[] = [];
  private activeLocatorHandlerEntry: LocatorHandlerEntry | null = null;
  private lastWaitResponseSeq = 0;
  private lastWaitRequestSeq = 0;
  private claimedResponseSeqs = new Set<number>();
  private claimedRequestSeqs = new Set<number>();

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
    this.openerPage = options.opener ?? null;
    this.viewport = viewportOf(options.viewport);
    this.videoImpl = options.videoPath ? new VideoImpl(options.videoPath) : null;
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
        await this.client.send(this.sessionId, 'mouse_up', {
          button: opts?.button ?? 'left',
          click_count: opts?.clickCount ?? 1,
        });
      },
      wheel: async (deltaX: number, deltaY: number) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, 'mouse_wheel', { delta_x: deltaX, delta_y: deltaY });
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
      navigateFrame: async (frameId, url, waitUntil, timeoutMs) => {
        const resp = await this.client.send(this.sessionId, 'navigate_frame', {
          frame_id: frameId,
          url,
          ...(waitUntil !== undefined ? { wait_until: waitUntil } : {}),
          ...(timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}),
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
      handleHost: () => this.handleHost(),
    });
    return this.frameTree;
  }

  private cachedHandleHost: HandleHost | null = null;

  private handleHost(): HandleHost {
    this.cachedHandleHost ??= {
      client: this.client,
      sessionId: this.sessionId,
      page: () => this,
      defaultTimeout: () => this.defaultTimeout,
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
   * After a navigation, so that the synchronous `frames()` / `frame()` / `mainFrame()` read the
   * new document. Bounded: a page held by a dialog must not hold the navigation.
   */
  private async refreshFramesAfterNavigation(): Promise<void> {
    const refresh = this.frameTreeOf().refresh().catch(() => {});
    const workers = this.syncWorkers().catch(() => {});
    const sw = this.browserContext?.syncServiceWorkers().catch(() => {}) ?? Promise.resolve();
    await Promise.race([
      Promise.all([refresh, workers, sw]),
      new Promise<void>((r) => setTimeout(r, 300)),
    ]);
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
    return (
      (this.listeners.get('filechooser')?.length ?? 0) > 0 ||
      (this.onceListeners.get('filechooser')?.length ?? 0) > 0 ||
      this.fileChooserWaiters.length > 0
    );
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
        const onceFns = [...(this.onceListeners.get('filechooser') ?? [])];
        if (onceFns.length > 0) {
          this.onceListeners.delete('filechooser');
        }
        const persistentFns = [...(this.listeners.get('filechooser') ?? [])];
        for (const fn of [...onceFns, ...persistentFns]) {
          try {
            await Promise.resolve(fn(fileChooser));
          } catch {
            // Avoid wedging loop if user listener throws
          }
        }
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
    if (
      (this.listeners.get('worker')?.length ?? 0) > 0 ||
      (this.onceListeners.get('worker')?.length ?? 0) > 0
    ) {
      return true;
    }
    for (const w of this.knownWorkers.values()) {
      if (w.hasCloseListeners()) return true;
    }
    return false;
  }

  private ensureWorkerFeed(): void {
    if (this.workerClient || this.closed) return;
    this.workerClient = new DaemonSocketClient(this.socketPath);
    this.syncSessionHook();
    this.workerTimer = setInterval(() => {
      if (!this.workerFlushing) void this.flushWorkers();
    }, 100);
    (this.workerTimer as { unref?: () => void }).unref?.();
    void this.flushWorkers();
  }

  private stopWorkerFeed(): void {
    if (this.workerTimer) {
      clearInterval(this.workerTimer);
      this.workerTimer = null;
    }
    const c = this.workerClient;
    this.workerClient = null;
    c?.close();
    this.syncSessionHook();
  }

  private async syncWorkers(): Promise<void> {
    if (this.closed) return;
    const sock = this.workerClient ?? new DaemonSocketClient(this.socketPath);
    const ephemeral = sock !== this.workerClient;
    try {
      const resp = await sock.send(this.sessionId, 'list_workers');
      this.reconcileWorkers(resp.data?.payload);
    } catch {
      // Best-effort worker sync
    } finally {
      if (ephemeral) sock.close();
    }
  }

  private async flushWorkers(): Promise<void> {
    const feed = this.workerClient;
    if (!feed || this.closed || this.workerFlushing) return;
    this.workerFlushing = true;
    try {
      const resp = await feed.send(this.sessionId, 'list_workers');
      this.reconcileWorkers(resp.data?.payload);
    } catch {
      // Best-effort worker sync
    } finally {
      this.workerFlushing = false;
    }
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
  // --- page.on('request' | 'response' | 'requestfinished' | 'requestfailed') ------------
  private networkClient: DaemonSocketClient | null = null;
  private networkSeq = 0;
  private networkReady: Promise<void> = Promise.resolve();
  private networkPump: Promise<void> = Promise.resolve();
  private networkTimer: ReturnType<typeof setInterval> | null = null;
  private networkFlushing = false;
  // --- page.on('frameattached' | 'framenavigated' | 'framedetached') --------------------
  private frameClient: DaemonSocketClient | null = null;
  private frameSeq = 0;
  private frameReady: Promise<void> = Promise.resolve();
  private framePump: Promise<void> = Promise.resolve();
  private frameTimer: ReturnType<typeof setInterval> | null = null;
  private frameFlushing = false;
  private downloadFeed: DownloadFeed | null = null;

  private hasDownloadConsumers(): boolean {
    return (this.listeners.get('download')?.length ?? 0) + (this.onceListeners.get('download')?.length ?? 0) > 0;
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
    const hasConsole = this.consoleClient !== null;
    const hasNetwork = this.networkClient !== null;
    const hasWorkers = this.workerClient !== null;
    const hasFrames = this.frameClient !== null;
    if (!hasConsole && !hasNetwork && !hasWorkers && !hasFrames) {
      this.client.setSessionHook(this.sessionId, null);
      return;
    }
    this.client.setSessionHook(this.sessionId, {
      before: async () => {
        if (this.consoleClient) await this.consoleReady;
        if (this.networkClient) await this.networkReady;
        if (this.frameClient) await this.frameReady;
      },
      after: async () => {
        if (this.consoleClient) await this.flushConsole();
        if (this.networkClient) await this.flushNetwork();
        if (this.workerClient) await this.flushWorkers();
        if (this.frameClient) await this.flushFrames();
      },
    });
  }

  private ensureConsoleFeed(fromStart = false): void {
    if (this.consoleClient || this.closed) return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.consoleClient = feed;
    // Only what is logged from now on is delivered, unless `fromStart` (a brand-new child page
    // whose context already had listeners before it opened).
    this.consoleReady = fromStart
      ? Promise.resolve()
      : this.readConsole(feed)
          .then((list) => {
            for (const ev of list) this.consoleSeq = Math.max(this.consoleSeq, ev.seq);
          })
          .catch(() => undefined);
    this.syncSessionHook();
    this.consoleTimer = setInterval(() => {
      // Never queue a read behind one that is still running.
      if (!this.consoleFlushing) void this.flushConsole();
    }, 100);
    (this.consoleTimer as { unref?: () => void }).unref?.();
    if (fromStart) {
      void this.flushConsole();
    }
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
    const feed = this.consoleClient;
    this.consoleClient = null;
    this.syncSessionHook();
    feed?.close();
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
    if (this.networkClient || this.closed) return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.networkClient = feed;
    this.networkReady = fromStart
      ? Promise.resolve()
      : this.readNetwork(feed, this.networkSeq)
          .then((list) => {
            for (const ev of list) this.networkSeq = Math.max(this.networkSeq, ev.seq);
          })
          .catch(() => undefined);
    this.syncSessionHook();
    this.networkTimer = setInterval(() => {
      if (!this.networkFlushing) void this.flushNetwork();
    }, 100);
    (this.networkTimer as { unref?: () => void }).unref?.();
    if (fromStart) {
      void this.flushNetwork();
    }
  }

  private flushNetwork(): Promise<void> {
    const run = async () => {
      const feed = this.networkClient;
      if (!feed || this.closed) return;
      this.networkFlushing = true;
      try {
        await this.networkReady;
        await this.deliverNetwork(feed);
      } finally {
        this.networkFlushing = false;
      }
    };
    this.networkPump = this.networkPump.then(run, run).catch(() => undefined);
    return this.networkPump;
  }

  private async deliverNetwork(feed: DaemonSocketClient): Promise<void> {
    const list = await this.readNetwork(feed, this.networkSeq);
    for (const ev of list) {
      if (ev.seq <= this.networkSeq) continue;
      this.networkSeq = ev.seq;
      const k = ev.kind;
      const reqUrl = String(k.url ?? '');
      if (!reqUrl) continue;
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
        const method = String(k.method ?? 'GET');
        const reqHeaders = headerRecord(k.request_headers);
        const errorText = String(k.error_text ?? 'failed');
        const reqObj = makeRequest({
          url: () => reqUrl,
          method: () => method,
          headers: () => reqHeaders,
          postData: () => (typeof k.post_data === 'string' ? k.post_data : null),
          resourceType: () => 'fetch',
          response: async () => null,
          failure: () => ({ errorText }),
        });
        this.emit('requestfailed', reqObj);
      }
    }
  }

  private hasNetworkListeners(): boolean {
    return ['request', 'response', 'requestfinished', 'requestfailed'].some(
      (e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0
    );
  }

  private stopNetworkFeed(): void {
    if (this.networkTimer) clearInterval(this.networkTimer);
    this.networkTimer = null;
    const feed = this.networkClient;
    this.networkClient = null;
    this.syncSessionHook();
    feed?.close();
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
    if (this.frameClient || this.closed) return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.frameClient = feed;
    this.frameReady = fromStart
      ? Promise.resolve()
      : this.readFrameEvents(feed, this.frameSeq)
          .then(async (list) => {
            const tree = this.frameTreeOf();
            for (const ev of list) {
              this.frameSeq = Math.max(this.frameSeq, ev.seq);
              tree.applyEvent(ev.kind);
            }
            // Seed from daemon snapshot via the dedicated feed socket (never `this.client`,
            // whose `before` hook awaits `this.frameReady` and would deadlock) so frames
            // attached before any ring eviction are present when `framedetached` arrives.
            const snapResp = await feed
              .send(this.sessionId, 'list_frames', {}, { privileged: true })
              .catch(() => null);
            const snap = snapResp?.data?.payload;
            if (Array.isArray(snap) && snap.length > 0) {
              tree.applySnapshot(snap as DaemonFrameSnapshot[]);
            }
          })
          .catch(() => undefined);
    this.syncSessionHook();
    this.frameTimer = setInterval(() => {
      if (!this.frameFlushing) void this.flushFrames();
    }, 100);
    (this.frameTimer as { unref?: () => void }).unref?.();
    if (fromStart) {
      void this.flushFrames();
    }
  }

  private flushFrames(): Promise<void> {
    const run = async () => {
      const feed = this.frameClient;
      if (!feed || this.closed) return;
      this.frameFlushing = true;
      try {
        await this.frameReady;
        await this.deliverFrames(feed);
      } finally {
        this.frameFlushing = false;
      }
    };
    this.framePump = this.framePump.then(run, run).catch(() => undefined);
    return this.framePump;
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
    return ['frameattached', 'framenavigated', 'framedetached'].some(
      (e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0
    );
  }

  private stopFrameFeed(): void {
    if (this.frameTimer) clearInterval(this.frameTimer);
    this.frameTimer = null;
    const feed = this.frameClient;
    this.frameClient = null;
    this.syncSessionHook();
    feed?.close();
  }

  private emit(event: string, ...args: unknown[]): void {
    const onceFns = [...(this.onceListeners.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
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
    if (this.browserContext && this.browserContext.getDefaultTimeoutOverride() !== undefined) {
      return true;
    }
    return this.initialActionTimeout !== undefined;
  }

  /**
   * Resolves the action timeout following Playwright's precedence:
   * per-call option > page.setDefaultTimeout > context.setDefaultTimeout > fallback.
   */
  resolveActionTimeout(override?: number, fallback = DEFAULT_ACTION_TIMEOUT_MS): number {
    if (override !== undefined) return override;
    if (this.defaultTimeoutOverride !== undefined) return this.defaultTimeoutOverride;
    if (this.browserContext) {
      const ctxTimeout = this.browserContext.getDefaultTimeoutOverride();
      if (ctxTimeout !== undefined) return ctxTimeout;
    } else if (this.initialActionTimeout !== undefined) {
      return this.initialActionTimeout;
    }
    return fallback;
  }

  /**
   * Resolves the navigation timeout following Playwright's precedence:
   * per-call option > page.setDefaultNavigationTimeout > page.setDefaultTimeout
   * > context.setDefaultNavigationTimeout > context.setDefaultTimeout > fallback.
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
      const ctxDefault = this.browserContext.getDefaultTimeoutOverride();
      if (ctxDefault !== undefined) return ctxDefault;
    } else {
      if (this.initialNavigationTimeout !== undefined) return this.initialNavigationTimeout;
      if (this.initialActionTimeout !== undefined) return this.initialActionTimeout;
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

  private targetLocator(selector: string, options?: { strict?: boolean }): Locator {
    const loc = this.locator(selector);
    return options?.strict ? loc : loc.first();
  }

  /** Shorthand for `page.locator(selector).fill(value)` (non-strict by default, matching Playwright). */
  async fill(selector: string, value: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).fill(value, options);
  }

  async click(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).click(options);
  }

  async dblclick(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).dblclick(options);
  }

  async focus(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).focus(options);
  }

  async hover(selector: string, options?: HoverOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).hover(options);
  }

  async press(selector: string, key: string, options?: PressOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).press(key, options);
  }

  async check(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).check(options);
  }

  async uncheck(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).uncheck(options);
  }

  async selectOption(
    selector: string,
    values: string | string[] | SelectOptionInput | SelectOptionInput[] | null,
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<string[]> {
    return this.targetLocator(selector, options).selectOption(values === null ? [] : values, options);
  }

  async setInputFiles(
    selector: string,
    files: string | string[] | FilePayload | FilePayload[],
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<void> {
    await this.targetLocator(selector, options).setInputFiles(files, options);
  }

  async textContent(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null> {
    return this.targetLocator(selector, options).textContent(options);
  }

  async innerText(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).innerText(options);
  }

  async innerHTML(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).innerHTML(options);
  }

  async getAttribute(selector: string, name: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null> {
    return this.targetLocator(selector, options).getAttribute(name, options);
  }

  async inputValue(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).inputValue(options);
  }

  async isVisible(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isVisible(options);
  }

  async isHidden(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isHidden(options);
  }

  async isEnabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isEnabled(options);
  }

  async isDisabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isDisabled(options);
  }

  async isChecked(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isChecked(options);
  }

  async isEditable(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isEditable(options);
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
    }
  ): Promise<Response | null> {
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    const resolved = this.resolveUrl(url);
    const resp = await this.client.send(this.sessionId, 'open', {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    await this.refreshFramesAfterNavigation();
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
      ...this.navigationWaitUntil(options?.waitUntil),
    });
    const cap = resp.data?.payload as { url?: string; http_status?: number } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    return this.makeDocumentResponse(cap?.http_status);
  }

  async goBack(options?: TimeoutOption): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'back',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(),
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    return null;
  }

  async goForward(options?: TimeoutOption): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'forward',
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(),
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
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

  async setContent(
    html: string,
    options?: {
      timeout?: number;
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    }
  ): Promise<void> {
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
    const wrapBox = typeof fn === 'function' || arg !== undefined;
    const rawExpr =
      typeof fn === 'function'
        ? `(${normalizeFnSource(fn.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${fn})(${serializeEvaluateArg(arg)})`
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

  async evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    return evalHandleOnHost<R, Arg>(this.handleHost(), pageFunction, arg);
  }

  async $(selector: string): Promise<ElementHandle | null> {
    return queryHandleOnHost(this.handleHost(), selector);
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

    const expression = `(async () => {
  const __v = await (
${rawExpr}
  );
  if (!__v) return { __pr_done: false };
  try {
    const __s = JSON.stringify(__v);
    if (__s === undefined) return { __pr_done: true, __pr_unserializable: true };
    return { __pr_done: true, __pr_val: JSON.parse(__s) };
  } catch {
    return { __pr_done: true, __pr_unserializable: true };
  }
})()`;

    await this.waitDialogReady();

    while (true) {
      if (this.closed) {
        throw new Error('page.waitForFunction: Target page, context or browser has been closed');
      }

      const remaining = hasTimeout ? deadline - Date.now() : undefined;
      if (remaining !== undefined && remaining <= 0) {
        break;
      }

      try {
        const resp = await this.client.send(this.sessionId, 'eval', {
          expression,
          ...(remaining !== undefined ? { timeout_ms: Math.max(1, Math.ceil(remaining)) } : {}),
        });
        const payload = resp.data?.payload as
          | { __pr_done?: boolean; __pr_val?: Awaited<R>; __pr_unserializable?: boolean }
          | null
          | undefined;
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
        if (isNavInterruptedError(err)) {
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

    throw new Error(`page.waitForFunction: Timeout ${timeoutLabel}ms exceeded.`);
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
    options?: TimeoutOption
  ): Promise<void> {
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
        if (matcher(cur)) return;
      } catch (err) {
        if (this.isFatalPollError(err)) throw err;
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new Error(`waitForURL timed out after ${timeout}ms (last URL: ${lastUrl})`);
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
      await this.waitForURL(options.url, { timeout });
      await awaitLoadIfNeeded();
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
        throw new Error(`waitForNavigation timed out after ${timeout}ms`);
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

  /** Request emitted at request-start; `.response()` waits for its matching response or failure. */
  private makeStartedRequest(
    reqUrl: string,
    startedSeq: number,
    kind: Record<string, unknown>
  ): Request {
    const method = String(kind.method ?? 'GET');
    const reqHeaders = headerRecord(kind.request_headers);
    const requestId = typeof kind.request_id === 'string' ? kind.request_id : undefined;
    const resourceType =
      typeof kind.resource_type === 'string' && kind.resource_type ? kind.resource_type : 'fetch';
    let responsePromise: Promise<Response | null> | null = null;
    const resolveResponse = (): Promise<Response | null> => {
      responsePromise ??= this.waitForRequestOutcome(startedSeq, reqUrl, method, requestId);
      return responsePromise;
    };
    return makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => reqHeaders,
      postData: () => (typeof kind.post_data === 'string' ? kind.post_data : null),
      resourceType: () => resourceType,
      response: resolveResponse,
      failure: () => null,
    });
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
    const resHeaders = headerRecord(kind.response_headers);
    const method = String(kind.method ?? 'GET');
    let resObj: Response;
    const request = makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => headerRecord(kind.request_headers),
      postData: () => (typeof kind.post_data === 'string' ? kind.post_data : null),
      resourceType: () => 'fetch',
      response: async () => resObj,
    });
    resObj = {
      url: () => reqUrl,
      status: () => status,
      statusText: () => String(kind.status_text ?? ''),
      ok: () => status === 0 || (status >= 200 && status < 300),
      headers: () => ({ ...resHeaders }),
      ...headerHelpers(() => resHeaders),
      request: () => request,
      body,
      text,
      json: async () => JSON.parse(await text()),
    };
    return resObj;
  }

  /** Response describing the main document after a navigation, or `null` for non-HTTP documents. */
  private makeDocumentResponse(reported: number | undefined): Response | null {
    const url = this.currentUrl;
    // An HTTP document always has a response, also when the engine could not read its status
    // in time: report 200 then, as before, rather than hand back `null`.
    if (typeof reported !== 'number' && !/^https?:/i.test(url)) return null;
    const status = typeof reported === 'number' ? reported : 200;
    const text = () => this.content();
    let docResponse: Response;
    const request = makeRequest({
      url: () => url,
      method: () => 'GET',
      headers: () => ({}),
      postData: () => null,
      resourceType: () => 'document',
      response: async () => docResponse,
    });
    docResponse = {
      url: () => url,
      status: () => status,
      statusText: () => '',
      ok: () => status >= 200 && status < 300,
      headers: () => ({}),
      ...headerHelpers(() => ({})),
      request: () => request,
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
    return docResponse;
  }

  async waitForResponse(
    predicate: string | RegExp | ((res: Response) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Response> {
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitResponseSeq;
    const start = Date.now();
    while (!this.closed && (timeout === 0 || Date.now() - start < timeout)) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 200,
        since_seq: startSeq,
        include_started: false,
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
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitRequestSeq;
    const start = Date.now();
    while (!this.closed && (timeout === 0 || Date.now() - start < timeout)) {
      const resp = await this.client.send(this.sessionId, 'get_network', {
        errors_only: false,
        clear: false,
        limit: 200,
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
        if (!reqUrl) continue;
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
    throw new Error(`waitForRequest timed out after ${timeout}ms`);
  }

  async flushNetworkNow(): Promise<void> {
    if (this.networkClient && !this.closed) {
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
    handler: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void> {
    this.routes.push({
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler,
    });
    await this.syncFetchPatterns();
  }

  async routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void> {
    const pattern = options?.url ?? '**/*';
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

  private getOrCreateWsRouteManager(): WsRouteManager {
    if (!this.wsRouteManager) {
      this.wsRouteManager = new WsRouteManager(
        () => this.browserContext?.wsRouteEntries() ?? [],
        matchesUrlPattern
      );
    }
    return this.wsRouteManager;
  }

  async ensureWsRouteInstalled(skipInitScript = false): Promise<void> {
    if (this.wsRouteInstalled) return;
    this.wsRouteInstalled = true;
    const manager = this.getOrCreateWsRouteManager();
    try {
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
        await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
      }
      await this.evaluate(WS_ROUTE_INIT_SCRIPT).catch(() => undefined);
    } catch (err) {
      this.wsRouteInstalled = false;
      throw err;
    }
  }

  async routeWebSocket(
    url: UrlMatcher,
    handler: (ws: WebSocketRoute) => Promise<void> | void
  ): Promise<void> {
    if (typeof handler !== 'function') {
      throw new Error('page.routeWebSocket: handler must be a function');
    }
    this.getOrCreateWsRouteManager().addPageRoute({ matcher: url, handler });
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

        let resolved = false;
        // Overrides from `route.fallback()`, seen by the next handlers and applied on continue.
        let overrides: { url?: string; method?: string; headers?: Record<string, string>; postData?: string | Uint8Array } = {};
        // One handler step at a time: it ends when the handler fulfills, aborts, continues or
        // falls back, also later than its return (a handler may answer from a timer).
        let stepDone = false;
        let settleStep: ((handled: boolean) => void) | null = null;
        const markHandled = (done: boolean) => {
          if (resolved || stepDone) throw new Error('Route is already handled!');
          stepDone = true;
          if (done) resolved = true;
          settleStep?.(done);
        };
        const postDataText = () =>
          overrides.postData !== undefined
            ? typeof overrides.postData === 'string'
              ? overrides.postData
              : Buffer.from(overrides.postData).toString('utf8')
            : (payload.post_data ?? null);
        const reqObj: Request = makeRequest({
          url: () => overrides.url ?? payload.url,
          method: () => overrides.method ?? payload.method,
          headers: () => overrides.headers ?? payload.headers ?? {},
          postData: postDataText,
          resourceType: () => payload.resource_type,
        });

        const routeObj: Route = {
          request: () => reqObj,
          fetch: async (opts) => {
            // Not `context.request`: its cookie lookups go through this page's session, which
            // is busy with the navigation waiting for this very request (a deadlock until the
            // navigation gives up). Chromium hands the intercepted request with the cookies it
            // sends; WebKit's interception does not see them, so they are read there. Cookies
            // the response sets are stored once the handler is done.
            const contextStore = contextCookieStore(this.browserContext);
            const sentCookies = Object.keys(reqObj.headers()).some((k) => k.toLowerCase() === 'cookie');
            const fetcher = new APIRequestContextImpl({
              cookies: {
                headerFor: async (url) => {
                  if (
                    sentCookies ||
                    (this.browserContext.engineName !== 'webkit' &&
                      this.browserContext.engineName !== 'ios-safari')
                  ) {
                    return undefined;
                  }
                  // Use a dedicated socket so cookie lookup never blocks behind an in-flight
                  // `page.evaluate()` / navigation on `primaryPage.client`.
                  const sock = new DaemonSocketClient(this.socketPath);
                  try {
                    const resp = await sock.send(this.sessionId, 'context_get_cookies', {
                      urls: [url],
                    });
                    const list = (resp.data?.payload as Cookie[] | undefined) ?? [];
                    const header = list.map((c) => `${c.name}=${c.value}`).join('; ');
                    return header || undefined;
                  } catch {
                    return undefined;
                  } finally {
                    sock.close();
                  }
                },
                store: async (url, setCookies) => {
                  void contextStore.store(url, setCookies).catch(() => {});
                },
                storageState: (opts) => contextStore.storageState(opts),
              },
            });
            return fetcher.fetch(opts?.url ?? reqObj.url(), {
              method: opts?.method ?? reqObj.method(),
              headers: opts?.headers ?? reqObj.headers(),
              data: opts?.postData ?? reqObj.postData() ?? undefined,
              maxRedirects: opts?.maxRedirects,
              timeout: opts?.timeout,
            });
          },
          fallback: async (opts) => {
            if (resolved || stepDone) throw new Error('Route is already handled!');
            overrides = { ...overrides, ...(opts ?? {}) };
            markHandled(false);
          },
          fulfill: async (opts?: RouteFulfillOptions) => {
            markHandled(true);
            // `response` (from `route.fetch()`) supplies the status, headers and body that the
            // options leave out, as in Playwright. Its body is already decoded and its length
            // may change, so its own encoding and length headers are dropped.
            const base = opts?.response;
            const baseHeaders: Record<string, string> = {};
            for (const [k, v] of Object.entries(base?.headers() ?? {})) {
              if (/^(content-length|content-encoding|transfer-encoding)$/i.test(k)) continue;
              baseHeaders[k.toLowerCase()] = v;
            }
            const headers: Record<string, string> = opts?.headers
              ? Object.fromEntries(Object.entries(opts.headers).map(([k, v]) => [k.toLowerCase(), String(v)]))
              : baseHeaders;
            if (base && opts?.body === undefined && opts?.json === undefined) {
              opts = { ...opts, body: new Uint8Array(await base.body()) };
            }
            let bodyBase64 = '';
            if (opts?.contentType) headers['content-type'] = opts.contentType;
            if (opts?.json !== undefined) {
              const jsonText = JSON.stringify(opts.json);
              if (!opts.contentType) headers['content-type'] = 'application/json';
              bodyBase64 = Buffer.from(jsonText, 'utf8').toString('base64');
            } else if (opts?.body !== undefined) {
              bodyBase64 =
                opts.body instanceof Uint8Array
                  ? Buffer.from(opts.body).toString('base64')
                  : Buffer.from(opts.body, 'utf8').toString('base64');
            }
            await routeClient.send(this.sessionId, 'resolve_route_intercept', {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: 'fulfill',
                status: opts?.status ?? base?.status() ?? 200,
                headers,
                body_base64: bodyBase64,
              },
            });
          },
          abort: async (errorCode?: string) => {
            const reason = abortReason(errorCode);
            markHandled(true);
            await routeClient.send(this.sessionId, 'resolve_route_intercept', {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: 'abort',
                error_reason: reason,
              },
            });
          },
          continue: async (opts) => {
            markHandled(true);
            opts = { ...overrides, ...(opts ?? {}) };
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
            // Page routes before context routes, the latest registered first; a handler that
            // calls `route.fallback()` passes the request on to the next one, as in Playwright.
            for (const entry of this.handlerChain(payload.url)) {
              stepDone = false;
              const handled = new Promise<boolean>((resolve) => {
                settleStep = resolve;
              });
              await entry.handler(routeObj, reqObj);
              if (await handled) break;
            }
            settleStep = null;
            stepDone = false;
            if (!resolved) {
              await routeObj.continue();
            }
          } catch {
            settleStep = null;
            stepDone = false;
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
    this.locatorHandlers = [];
    this.activeLocatorHandlerEntry = null;
    const rc = this.routeClient;
    this.routeClient = null;
    const rcc = this.routeControlClient;
    this.routeControlClient = null;
    if (rcc) {
      try {
        await Promise.race([
          rcc.send(this.sessionId, 'set_network_routes', { patterns: [] }, { privileged: true }),
          new Promise<void>((resolve) => setTimeout(resolve, 500)),
        ]);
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
    const fcc = this.fileChooserControlClient;
    this.fileChooserControlClient = null;
    if (fcc) {
      try {
        await Promise.race([
          fcc.send(this.sessionId, 'set_file_chooser_interception', { enabled: false }),
          new Promise<void>((resolve) => setTimeout(resolve, 500)),
        ]);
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
        const resp = await Promise.race([
          stopClient.send(this.sessionId, 'stop_video', undefined, { privileged: true }),
          new Promise<null>((resolve) => setTimeout(() => resolve(null), 15_000)),
        ]);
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
    this.browserContext?.unregisterPage(this);
    this.emit('close');
  }

  async close(): Promise<void> {
    if (this.closed) return;
    await this.flushNetworkNow().catch(() => undefined);
    await this.flushHarRecorders();
    this.closed = true;
    onPageUrl(this.sessionId, null);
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
    if (this.consoleClient) {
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
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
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
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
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
    const events =
      event !== undefined
        ? [event]
        : Array.from(new Set([...this.listeners.keys(), ...this.onceListeners.keys()]));
    for (const ev of events) {
      const fns = [
        ...(this.listeners.get(ev) ?? []),
        ...(this.onceListeners.get(ev) ?? []),
      ];
      for (const fn of fns) {
        this.off(ev, fn);
      }
      this.listeners.delete(ev);
      this.onceListeners.delete(ev);
    }
  }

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
    const rawTimeout =
      typeof optionsOrPredicate === 'function' ? undefined : optionsOrPredicate?.timeout;
    const timeout = this.resolveActionTimeout(rawTimeout);
    if (event === 'filechooser') {
      return await raceTestAbort(
        new Promise<FileChooser>((resolve, reject) => {
          let settled = false;
          const finish = (fc: FileChooser) => {
            if (settled) return;
            settled = true;
            if (timer) clearTimeout(timer);
            this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
            resolve(fc);
          };
          const fail = (err: unknown) => {
            if (settled) return;
            settled = true;
            if (timer) clearTimeout(timer);
            this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
            reject(err);
          };
          const timer =
            timeout === 0
              ? null
              : setTimeout(() => {
                  fail(new Error(`waitForEvent('filechooser') timed out after ${timeout}ms`));
                }, timeout);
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
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                if (settled) return;
                settled = true;
                this.dialogWaiters = this.dialogWaiters.filter((w) => w !== waiter);
                reject(new Error(`waitForEvent('dialog') timed out after ${timeout}ms`));
              }, timeout);
        const waiter = (dialog: Dialog) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          resolve(dialog);
        };
        this.dialogWaiters.push(waiter);
      }));
    }

    if (event === 'popup') {
      this.ensurePopupLoop();
      return await raceTestAbort(new Promise<Page>((resolve, reject) => {
        let settled = false;
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                if (settled) return;
                settled = true;
                this.popupWaiters = this.popupWaiters.filter((w) => w !== waiter);
                reject(new Error(`waitForEvent('popup') timed out after ${timeout}ms`));
              }, timeout);
        const waiter = (popupPage: Page) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          resolve(popupPage);
        };
        this.popupWaiters.push(waiter);
      }));
    }

    return await raceTestAbort(new Promise<unknown>((resolve, reject) => {
      let settled = false;
      const finish = (val: unknown) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        this.off(event, handler);
        resolve(val);
      };
      const fail = (err: unknown) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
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
        Promise.resolve(predicate(val))
          .then((matched) => {
            if (matched) finish(val);
          })
          .catch((err) => fail(err));
      };
      const timer =
        timeout === 0
          ? null
          : setTimeout(() => {
              fail(new Error(`waitForEvent('${event}') timed out after ${timeout}ms`));
            }, timeout);
      this.on(event, handler);
    }));
  }

  /** Internal: used by BrowserContextImpl to forward page events without skipping initial events on new child tabs. */
  attachContextForwarder(
    event: string,
    listener: (...args: any[]) => unknown,
    fromStart = false
  ): void {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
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
    return new LocatorImpl(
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

const FORWARDED_PAGE_EVENTS = new Set([
  'console',
  'pageerror',
  'dialog',
  'request',
  'response',
  'requestfinished',
  'requestfailed',
]);

export class BrowserContextImpl implements BrowserContext {
  /** Set by the runner right after the context is created. */
  request!: APIRequestContext;
  private primaryPage: PageImpl;
  private openPages: PageImpl[];
  private recordedVideos: VideoImpl[] = [];
  private listeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private onceListeners: Map<string, Array<(...args: any[]) => unknown>> = new Map();
  private pageForwarders: Map<PageImpl, Map<string, (...args: any[]) => unknown>> = new Map();
  /** `browser.newContext()`: the leased page is handed out by the first `newPage()`. */
  private primaryDeferred = false;
  private contextRoutes: RouteEntry[] = [];
  private harRecorders: HarRecorder[] = [];
  private contextWsRoutes: WsRouteEntry[] = [];
  private contextWsInitScriptAdded = false;
  private contextBindings: Map<
    string,
    {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      callback: (source: BindingSource, ...args: any[]) => any;
      needsHandle: boolean;
    }
  > = new Map();
  private clockImpl: ClockImpl | null = null;
  private tracingImpl: TracingImpl | null = null;
  private defaultTimeoutOverride?: number;
  private defaultNavigationTimeoutOverride?: number;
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

  get clock(): Clock {
    if (!this.clockImpl) {
      this.clockImpl = new ClockImpl({
        addInitScript: (script) => this.addInitScript(script),
        pages: () =>
          this.openPages
            .filter((p) => !p.isClosed())
            .map((p) => ({ evaluate: (script: string) => p.evaluate(script) })),
        browserName: () => this.engineName,
      });
    }
    return this.clockImpl;
  }

  get tracing(): Tracing {
    if (!this.tracingImpl) {
      this.tracingImpl = new TracingImpl({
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
  private serviceWorkerClient: DaemonSocketClient | null = null;
  private knownServiceWorkers: Map<string, WorkerImpl> = new Map();
  private serviceWorkerTimer: ReturnType<typeof setInterval> | null = null;
  private serviceWorkerFlushing = false;

  routeEntries(): RouteEntry[] {
    return this.contextRoutes;
  }

  wsRouteEntries(): WsRouteEntry[] {
    return this.contextWsRoutes;
  }

  /** Routes every page of the context, also pages opened later (as Playwright's `context.route`). */
  async route(
    url: UrlMatcher,
    handler: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void> {
    this.contextRoutes.push({ matcher: url, cdpPattern: toCdpFetchPattern(url), handler });
    await this.syncPageRoutes();
  }

  /** Serves matching requests from a HAR archive, or records live traffic when `options.update` is true. */
  async routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void> {
    const pattern = options?.url ?? '**/*';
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
  startHarRecording(options: RecordHarOptions, baseDir?: string): void {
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
      this.contextWsInitScriptAdded = true;
      await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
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

  constructor(page: PageImpl) {
    this.primaryPage = page;
    this.openPages = [page];
    const primaryVideo = page.videoHandle();
    if (primaryVideo) {
      this.recordedVideos.push(primaryVideo);
    }
    if (page.initOptions.actionTimeout !== undefined) {
      this.defaultTimeoutOverride = page.initOptions.actionTimeout;
    }
    if (page.initOptions.navigationTimeout !== undefined) {
      this.defaultNavigationTimeoutOverride = page.initOptions.navigationTimeout;
    }
    page.setBrowserContext(this);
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
    const childClient = new DaemonSocketClient(this.primaryPage.socketPath);
    const child = new PageImpl(childClient, this.primaryPage.socketPath, sessionId, {
      ...this.primaryPage.initOptions,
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
    return (
      (this.listeners.get(event)?.length ?? 0) > 0 ||
      (this.onceListeners.get(event)?.length ?? 0) > 0
    );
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
    const onceFns = [...(this.onceListeners.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
        this.detachForwarderFromAllPages(event);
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

  private async emitAsync(event: string, ...args: unknown[]): Promise<void> {
    const onceFns = [...(this.onceListeners.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
        this.detachForwarderFromAllPages(event);
      }
    }
    const persistentFns = [...(this.listeners.get(event) ?? [])];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        await Promise.resolve(fn(...args));
      } catch {
        // Listener error ignored
      }
    }
  }

  hasPageWaiters(): boolean {
    return this.hasListeners('page');
  }

  unregisterPage(page: PageImpl): void {
    this.detachAllForwardersFromPage(page);
    this.openPages = this.openPages.filter((p) => p !== page);
  }

  async newPage(): Promise<Page> {
    if (this.primaryDeferred) {
      this.primaryDeferred = false;
      this.attachAllForwardersToPage(this.primaryPage, false);
      this.emit('page', this.primaryPage);
      if (this.hasPageWaiters()) {
        this.primaryPage.ensurePopupLoop();
      }
      return this.primaryPage;
    }
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_new_page'
    );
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
    if (this.serviceWorkerClient || this.closed) return;
    this.serviceWorkerClient = new DaemonSocketClient(this.primaryPage.socketPath);
    this.serviceWorkerTimer = setInterval(() => {
      if (!this.serviceWorkerFlushing) void this.flushServiceWorkers();
    }, 100);
    (this.serviceWorkerTimer as { unref?: () => void }).unref?.();
    void this.flushServiceWorkers();
  }

  private stopServiceWorkerFeed(): void {
    if (this.serviceWorkerTimer) {
      clearInterval(this.serviceWorkerTimer);
      this.serviceWorkerTimer = null;
    }
    const c = this.serviceWorkerClient;
    this.serviceWorkerClient = null;
    c?.close();
  }

  async syncServiceWorkers(): Promise<void> {
    if (this.closed || this.primaryPage.isClosed()) return;
    const sock = this.serviceWorkerClient ?? new DaemonSocketClient(this.primaryPage.socketPath);
    const ephemeral = sock !== this.serviceWorkerClient;
    try {
      const resp = await sock.send(this.primaryPage.sessionId, 'list_service_workers');
      this.reconcileServiceWorkers(resp.data?.payload);
    } catch {
      // Best-effort service worker sync
    } finally {
      if (ephemeral) sock.close();
    }
  }

  private async flushServiceWorkers(): Promise<void> {
    const feed = this.serviceWorkerClient;
    if (!feed || this.closed || this.primaryPage.isClosed() || this.serviceWorkerFlushing) return;
    this.serviceWorkerFlushing = true;
    try {
      const resp = await feed.send(this.primaryPage.sessionId, 'list_service_workers');
      this.reconcileServiceWorkers(resp.data?.payload);
    } catch {
      // Best-effort service worker sync
    } finally {
      this.serviceWorkerFlushing = false;
    }
  }

  private reconcileServiceWorkers(raw: unknown): void {
    if (!Array.isArray(raw)) return;
    const liveIds = new Set<string>();
    const newlyAdded: WorkerImpl[] = [];
    for (const item of raw as Array<{ worker_id?: string; url?: string }>) {
      if (!item || typeof item.worker_id !== 'string' || !item.worker_id) continue;
      liveIds.add(item.worker_id);
      if (!this.knownServiceWorkers.has(item.worker_id)) {
        const w = new WorkerImpl(
          this.primaryPage.client,
          this.primaryPage.sessionId,
          item.worker_id,
          typeof item.url === 'string' ? item.url : '',
          () => this.defaultTimeoutOverride ?? DEFAULT_ACTION_TIMEOUT_MS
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
  on(event: string, listener: (...args: any[]) => unknown): this {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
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
  once(event: string, listener: (...args: any[]) => unknown): this {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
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
  off(event: string, listener: (...args: any[]) => unknown): this {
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
  removeListener(event: string, listener: (...args: any[]) => unknown): this {
    return this.off(event, listener);
  }

  removeAllListeners(event?: string): this {
    if (event === undefined) {
      this.listeners.clear();
      this.onceListeners.clear();
      this.stopServiceWorkerFeed();
      for (const forwarded of FORWARDED_PAGE_EVENTS) {
        this.detachForwarderFromAllPages(forwarded);
      }
    } else {
      this.listeners.delete(event);
      this.onceListeners.delete(event);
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
    optionsOrPredicate?: WaitForEventOptions<any>
  ): Promise<any> {
    const predicate =
      typeof optionsOrPredicate === 'function'
        ? optionsOrPredicate
        : optionsOrPredicate?.predicate;
    const rawTimeout =
      typeof optionsOrPredicate === 'function' ? undefined : optionsOrPredicate?.timeout;
    const timeout = rawTimeout ?? this.defaultTimeoutOverride ?? DEFAULT_ACTION_TIMEOUT_MS;
    return await raceTestAbort(
      new Promise<unknown>((resolve, reject) => {
        let settled = false;
        const finish = (val: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          this.off(event, handler);
          resolve(val);
        };
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          this.off(event, handler);
          reject(err);
        };
        const handler = (...args: unknown[]) => {
          const val = args.length <= 1 ? args[0] : args;
          if (!predicate) {
            finish(val);
            return;
          }
          Promise.resolve(predicate(val))
            .then((matched) => {
              if (matched) finish(val);
            })
            .catch((err) => fail(err));
        };
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                fail(new Error(`context.waitForEvent('${event}') timed out after ${timeout}ms`));
              }, timeout);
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

  async grantPermissions(permissions: string[], options?: { origin?: string }): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_grant_permissions', {
      permissions,
      origin: options?.origin ?? null,
    });
  }

  async clearPermissions(): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_clear_permissions');
  }

  async setOffline(offline: boolean): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_set_offline', {
      offline: Boolean(offline),
    });
  }

  async setGeolocation(geolocation: Geolocation | null): Promise<void> {
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_set_geolocation', {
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

  async setExtraHTTPHeaders(headers: Record<string, string>): Promise<void> {
    const copy: Record<string, string> = { ...headers };
    await this.primaryPage.client.send(this.primaryPage.sessionId, 'context_set_extra_headers', {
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
    await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_add_init_script',
      {
        script: resolved,
        page_only: false,
      }
    );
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
    const resp = await this.primaryPage.client.send(
      this.primaryPage.sessionId,
      'context_storage_state',
      { indexed_db: !!options?.indexedDB }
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
    this.tracingImpl?.dispose();
    this.stopServiceWorkerFeed();
    for (const sw of this.knownServiceWorkers.values()) {
      sw.markClosed();
    }
    this.knownServiceWorkers.clear();
    for (const forwarded of FORWARDED_PAGE_EVENTS) {
      this.detachForwarderFromAllPages(forwarded);
    }
    this.contextWsRoutes = [];
    const children = this.openPages.filter((p) => p !== this.primaryPage);
    for (const child of children) {
      await child.close();
    }
    await this.primaryPage.cleanup();
    this.primaryPage.markClosed();
    if (this.closeHook) {
      const hook = this.closeHook;
      this.closeHook = null;
      await hook();
    }
    this.emit('close', this);
    this.listeners.clear();
    this.onceListeners.clear();
    if (harFlushError !== null) {
      throw harFlushError;
    }
  }
}

const REDIRECT_STATUSES = [301, 302, 303, 307, 308];

function safeUrlPredicate(url: string, predicate: (url: URL) => boolean): boolean {
  try {
    return predicate(new URL(url));
  } catch {
    return false;
  }
}

function removeHeader(headers: Record<string, string>, name: string): void {
  for (const k of Object.keys(headers)) if (k.toLowerCase() === name.toLowerCase()) delete headers[k];
}

/** Every `Set-Cookie` of a response (one per header line). */
function setCookieValues(headers: Headers): string[] {
  const h = headers as Headers & { getSetCookie?: () => string[] };
  if (typeof h.getSetCookie === 'function') return h.getSetCookie();
  const single = headers.get('set-cookie');
  return single ? [single] : [];
}

/** Where an API request context reads and stores cookies. */
export interface RequestCookieStore {
  headerFor(url: string): Promise<string | undefined>;
  store(url: string, setCookies: string[]): Promise<void>;
  storageState(options?: { indexedDB?: boolean }): Promise<StorageState>;
}

/** A standalone jar (`request` fixture, `playwright.request.newContext`). */
export function jarCookieStore(jar: CookieJar): RequestCookieStore {
  return {
    headerFor: async (url) => jar.headerFor(url),
    store: async (url, setCookies) => jar.storeFromResponse(url, setCookies),
    storageState: async () => ({ cookies: jar.all(), origins: [] }),
  };
}

/** The browser context's own cookies (`context.request`, `page.request`), as in Playwright. */
export function contextCookieStore(context: BrowserContextImpl): RequestCookieStore {
  return {
    headerFor: async (url) => {
      const cookies = await context.cookies(url);
      return cookies.length ? cookies.map((c) => `${c.name}=${c.value}`).join('; ') : undefined;
    },
    store: async (url, setCookies) => {
      if (setCookies.length === 0) return;
      // Expired cookies included: handed to the browser, they delete its copy (as Playwright).
      const parsed = CookieJar.parseSetCookies(url, setCookies);
      if (parsed.length) await context.addCookies(parsed as AddCookieInput[]);
    },
    storageState: (opts) => context.storageState(opts),
  };
}

export interface APIRequestContextInit {
  baseURL?: string;
  extraHTTPHeaders?: Record<string, string>;
  ignoreHTTPSErrors?: boolean;
  cookies?: RequestCookieStore;
  /** Default timeout of each request, in ms (0: none). */
  timeout?: number;
}

export class APIRequestContextImpl implements APIRequestContext {
  private baseURL?: string;
  private extraHeaders: Record<string, string>;
  private ignoreHTTPSErrors: boolean;
  private cookieStore: RequestCookieStore;
  private timeout: number;
  private disposed: string | null = null;

  constructor(baseURLOrInit?: string | APIRequestContextInit, extraHeaders?: Record<string, string>) {
    const init: APIRequestContextInit =
      typeof baseURLOrInit === 'object' && baseURLOrInit !== null
        ? baseURLOrInit
        : { baseURL: baseURLOrInit, extraHTTPHeaders: extraHeaders };
    this.baseURL = init.baseURL;
    this.extraHeaders = init.extraHTTPHeaders ?? {};
    this.ignoreHTTPSErrors = !!init.ignoreHTTPSErrors;
    this.cookieStore = init.cookies ?? jarCookieStore(new CookieJar());
    // Playwright's default: 30 s per request (0 disables it).
    this.timeout = init.timeout ?? 30_000;
  }

  async get(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'GET' });
  }

  async head(url: string, options?: APIRequestOptions): Promise<APIResponse> {
    return this.fetch(url, { ...options, method: 'HEAD' });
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

  async storageState(options?: StorageStateOptions): Promise<StorageState> {
    if (this.disposed !== null) {
      throw new Error(`apiRequestContext.storageState: ${this.disposed}`);
    }
    const state = await this.cookieStore.storageState(
      options?.indexedDB !== undefined ? { indexedDB: options.indexedDB } : undefined
    );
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

  async dispose(options?: { reason?: string }): Promise<void> {
    this.disposed = options?.reason ?? 'Request context disposed.';
  }

  setExtraHTTPHeaders(headers: Record<string, string>): void {
    this.extraHeaders = { ...headers };
  }

  async fetch(
    urlOrRequest: string | { url(): string; method(): string; headers(): Record<string, string>; postData(): string | null },
    options?: APIRequestOptions & { method?: string }
  ): Promise<APIResponse> {
    if (this.disposed !== null) {
      throw new Error(`apiRequestContext.fetch: ${this.disposed}`);
    }
    let url: string;
    let inherited: { method?: string; headers?: Record<string, string>; data?: string } = {};
    if (typeof urlOrRequest === 'string') {
      url = urlOrRequest;
    } else {
      url = urlOrRequest.url();
      inherited = {
        method: urlOrRequest.method(),
        headers: urlOrRequest.headers(),
        data: urlOrRequest.postData() ?? undefined,
      };
    }
    const resolved = this.baseURL ? new URL(url, this.baseURL).toString() : url;
    const u = new URL(resolved);
    if (options?.params) {
      const params =
        options.params instanceof URLSearchParams
          ? [...options.params.entries()]
          : typeof options.params === 'string'
            ? [...new URLSearchParams(options.params).entries()]
            : Object.entries(options.params);
      for (const [k, v] of params) u.searchParams.append(k, String(v));
    }
    // Header names are case-insensitive: a later source replaces an earlier one, as in Playwright.
    const headers: Record<string, string> = {};
    const setHeader = (name: string, value: string) => {
      removeHeader(headers, name);
      headers[name] = value;
    };
    for (const source of [this.extraHeaders, inherited.headers ?? {}, options?.headers ?? {}]) {
      for (const [k, v] of Object.entries(source)) setHeader(k, String(v));
    }
    const hasHeader = (name: string) => Object.keys(headers).some((k) => k.toLowerCase() === name);
    let body: string | Uint8Array | FormData | undefined = inherited.data;
    if (options?.data !== undefined) {
      if (typeof options.data === 'string') {
        body = options.data;
      } else if (options.data instanceof Uint8Array) {
        body = options.data;
      } else {
        body = JSON.stringify(options.data);
        if (!hasHeader('content-type')) headers['content-type'] = 'application/json';
      }
    } else if (options?.form !== undefined) {
      const form = options.form instanceof FormData ? options.form : null;
      if (form) {
        body = new URLSearchParams(
          [...form.entries()].map(([k, v]) => [k, String(v)] as [string, string])
        ).toString();
      } else {
        body = new URLSearchParams(
          Object.entries(options.form as Record<string, string | number | boolean>).map(
            ([k, v]) => [k, String(v)] as [string, string]
          )
        ).toString();
      }
      if (!hasHeader('content-type')) headers['content-type'] = 'application/x-www-form-urlencoded';
    } else if (options?.multipart instanceof FormData) {
      body = options.multipart;
    } else if (options?.multipart !== undefined) {
      const fd = new FormData();
      for (const [k, v] of Object.entries(options.multipart)) {
        if (v && typeof v === 'object' && 'buffer' in v) {
          const file = v as { name: string; mimeType?: string; buffer: Uint8Array };
          fd.append(k, new Blob([file.buffer], { type: file.mimeType ?? 'application/octet-stream' }), file.name);
        } else {
          fd.append(k, String(v));
        }
      }
      body = fd;
    }
    const method = (options?.method ?? inherited.method ?? 'GET').toUpperCase();
    // Redirects are followed here, one hop at a time, so that cookies set on the way are kept
    // and sent, as Playwright's request context does. `maxRedirects: 0` returns the 3xx
    // response itself; `N` follows at most N redirects and throws beyond (default 20).
    const limit = options?.maxRedirects ?? 20;
    const timeout = options?.timeout ?? this.timeout;
    const signal = timeout > 0 ? AbortSignal.timeout(timeout) : undefined;
    let target = u.toString();
    let currentMethod = method;
    let payload = body;
    let res: globalThis.Response;
    for (let hops = 0; ; hops++) {
      const hopHeaders = { ...headers };
      const cookieHeader = await this.cookieStore.headerFor(target);
      if (cookieHeader && !Object.keys(hopHeaders).some((k) => k.toLowerCase() === 'cookie')) {
        hopHeaders.cookie = cookieHeader;
      }
      try {
        if (this.ignoreHTTPSErrors && target.startsWith('https:')) {
          res = await insecureHttpsFetch(
            target,
            currentMethod,
            hopHeaders,
            currentMethod === 'GET' || currentMethod === 'HEAD' ? undefined : payload,
            signal
          );
        } else {
          res = await globalThis.fetch(target, {
            redirect: 'manual',
            method: currentMethod,
            headers: hopHeaders,
            body: currentMethod === 'GET' || currentMethod === 'HEAD' ? undefined : payload,
            signal,
          });
        }
      } catch (err) {
        if (signal?.aborted) throw new Error(`Request timed out after ${timeout}ms`);
        throw err;
      }
      await this.cookieStore.store(target, setCookieValues(res.headers));
      const location = res.headers.get('location');
      if (limit === 0 || !REDIRECT_STATUSES.includes(res.status) || !location) break;
      if (hops >= limit) {
        await res.body?.cancel();
        throw new Error(`Max redirect count of ${limit} exceeded`);
      }
      await res.body?.cancel();
      const next = new URL(location, target);
      // The cookies of the next hop come from the jar; credentials do not go to another origin.
      removeHeader(headers, 'cookie');
      if (next.origin !== new URL(target).origin) {
        removeHeader(headers, 'authorization');
        removeHeader(headers, 'proxy-authorization');
      }
      target = next.toString();
      // As Playwright: 301/302 after a POST, and 303 after anything but GET/HEAD, continue as
      // GET without a body or its content headers.
      if (
        ((res.status === 301 || res.status === 302) && currentMethod === 'POST') ||
        (res.status === 303 && currentMethod !== 'GET' && currentMethod !== 'HEAD')
      ) {
        currentMethod = 'GET';
        payload = undefined;
        for (const h of ['content-encoding', 'content-language', 'content-length', 'content-location', 'content-type']) {
          removeHeader(headers, h);
        }
      }
    }
    const bodyBytes = Buffer.from(await res.arrayBuffer());
    const hdrObj: Record<string, string> = {};
    const hdrArray: Array<{ name: string; value: string }> = [];
    res.headers.forEach((val, key) => {
      if (key.toLowerCase() === 'set-cookie') return;
      hdrObj[key] = val;
      hdrArray.push({ name: key, value: val });
    });
    const setCookies = setCookieValues(res.headers);
    if (setCookies.length) {
      hdrObj['set-cookie'] = setCookies.join('\n');
      for (const v of setCookies) hdrArray.push({ name: 'Set-Cookie', value: v });
    }
    const finalUrl = target;
    const status = res.status;
    const statusText = res.statusText;
    const response: APIResponse = {
      // Playwright's channel-owner tag, which `expect(...).toBeOK()` checks.
      ...({ _apiName: 'APIResponse' } as object),
      status: () => status,
      statusText: () => statusText,
      ok: () => status >= 200 && status <= 299,
      url: () => finalUrl,
      headers: () => ({ ...hdrObj }),
      headersArray: () => hdrArray.map((h) => ({ ...h })),
      headerValue: async (name: string) => {
        const lower = name.toLowerCase();
        const values = hdrArray.filter((h) => h.name.toLowerCase() === lower).map((h) => h.value);
        return values.length ? values.join(lower === 'set-cookie' ? '\n' : ', ') : null;
      },
      headerValues: async (name: string) => {
        const lower = name.toLowerCase();
        return hdrArray.filter((h) => h.name.toLowerCase() === lower).map((h) => h.value);
      },
      body: async () => Buffer.from(bodyBytes),
      text: async () => bodyBytes.toString('utf8'),
      json: async () => JSON.parse(bodyBytes.toString('utf8')),
      dispose: async () => {},
    };
    if (options?.failOnStatusCode && (status < 200 || status >= 400)) {
      let text = bodyBytes.toString('utf8');
      if (text.length > 1000) text = text.substring(0, 997) + '...';
      throw new Error(`${status} ${statusText}${text ? `\nResponse text:\n${text}` : ''}`);
    }
    return response;
  }
}

async function insecureHttpsFetch(
  url: string,
  method: string,
  headers: Record<string, string>,
  body: string | Uint8Array | FormData | undefined,
  signal?: AbortSignal
): Promise<globalThis.Response> {
  const reqHeaders: Record<string, string> = { ...headers };
  let bodyBuf: Buffer | undefined;
  if (body instanceof FormData) {
    const tmp = new globalThis.Response(body);
    const ct = tmp.headers.get('content-type');
    if (ct && !Object.keys(reqHeaders).some((k) => k.toLowerCase() === 'content-type')) {
      reqHeaders['content-type'] = ct;
    }
    bodyBuf = Buffer.from(await tmp.arrayBuffer());
  } else if (typeof body === 'string') {
    bodyBuf = Buffer.from(body, 'utf8');
  } else if (body instanceof Uint8Array) {
    bodyBuf = Buffer.from(body.buffer, body.byteOffset, body.byteLength);
  }
  return new Promise<globalThis.Response>((resolve, reject) => {
    const req = https.request(
      url,
      { method, headers: reqHeaders, rejectUnauthorized: false, signal },
      (res) => {
        const chunks: Buffer[] = [];
        res.on('data', (c: Buffer) => chunks.push(c));
        res.on('end', () => {
          const hdrs = new Headers();
          for (const [k, v] of Object.entries(res.headers)) {
            if (v === undefined) continue;
            if (Array.isArray(v)) {
              for (const item of v) hdrs.append(k, item);
            } else {
              hdrs.append(k, v);
            }
          }
          const status = res.statusCode ?? 200;
          let raw: Buffer = Buffer.concat(chunks);
          // 204/205/304 responses cannot carry a body in the Fetch Response constructor.
          if (status === 204 || status === 205 || status === 304) {
            resolve(
              new globalThis.Response(null, {
                status,
                statusText: res.statusMessage ?? '',
                headers: hdrs,
              })
            );
            return;
          }
          const encHeader = res.headers['content-encoding'];
          if (encHeader && raw.length > 0) {
            const encodings = (Array.isArray(encHeader) ? encHeader.join(',') : encHeader)
              .split(',')
              .map((s) => s.trim().toLowerCase())
              .filter(Boolean)
              .reverse();
            try {
              for (const enc of encodings) {
                if (enc === 'gzip' || enc === 'x-gzip') {
                  raw = zlib.gunzipSync(raw);
                } else if (enc === 'deflate') {
                  try {
                    raw = zlib.inflateSync(raw);
                  } catch {
                    raw = zlib.inflateRawSync(raw);
                  }
                } else if (enc === 'br') {
                  raw = zlib.brotliDecompressSync(raw);
                } else if (enc === 'identity') {
                  // no-op
                }
              }
            } catch (err) {
              reject(err);
              return;
            }
          }
          resolve(
            new globalThis.Response(new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength), {
              status,
              statusText: res.statusMessage ?? '',
              headers: hdrs,
            })
          );
        });
        res.on('error', reject);
      }
    );
    req.on('error', reject);
    if (bodyBuf) req.write(bodyBuf);
    req.end();
  });
}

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
instrumentApi(BrowserContextImpl.prototype, 'browserContext', undefined, [
  'attachChildSession',
  'syncPageRoutes',
  'syncServiceWorkers',
  'flushServiceWorkers',
  'videos',
  'startHarRecording',
  'isTracingActive',
]);
instrumentApi(APIRequestContextImpl.prototype, 'apiRequestContext');
instrumentApi(VideoImpl.prototype, 'video', undefined, [
  'markFinalized',
  'markFailed',
  'isFinalized',
]);

export async function createStandaloneRequestContext(
  options: APIRequestNewContextOptions = {}
): Promise<APIRequestContext> {
  const jar = new CookieJar();
  if (options.storageState) {
    let state: StorageState | undefined;
    if (typeof options.storageState === 'string') {
      const raw = await fs.readFile(path.resolve(process.cwd(), options.storageState), 'utf8');
      state = JSON.parse(raw) as StorageState;
    } else {
      state = options.storageState;
    }
    if (Array.isArray(state?.cookies)) {
      jar.add(state.cookies);
    }
  }
  return new APIRequestContextImpl({
    baseURL: options.baseURL,
    extraHTTPHeaders: options.extraHTTPHeaders,
    ignoreHTTPSErrors: options.ignoreHTTPSErrors,
    cookies: jarCookieStore(jar),
    timeout: options.timeout,
  });
}
