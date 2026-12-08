import fs from 'node:fs/promises';
import path from 'node:path';
import { DaemonSocketClient } from './ipc.ts';
import { LocatorImpl } from './locator.ts';
import type {
  APIRequestContext,
  APIRequestOptions,
  APIResponse,
  AriaRole,
  BrowserContext,
  ByRoleOptions,
  Keyboard,
  Locator,
  LocatorFilterOptions,
  Mouse,
  Page,
  Request,
  Response,
  Route,
  RouteFulfillOptions,
  ScreenshotOptions,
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
    /^(?:async\s+)?function\b/.test(trimmed) ||
    /^(?:async\s+)?\(/.test(trimmed) ||
    /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed)
  ) {
    return trimmed;
  }
  if (trimmed.startsWith('async ')) {
    const rest = trimmed.slice('async '.length).trimStart();
    if (/^[A-Za-z_$][\w$]*\s*\(/.test(rest)) {
      return `async function ${rest}`;
    }
  } else if (/^[A-Za-z_$][\w$]*\s*\(/.test(trimmed)) {
    return `function ${trimmed}`;
  }
  return trimmed;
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

export class PageImpl implements Page {
  readonly [PAGE_BRAND] = true;
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  readonly baseURL?: string;
  readonly defaultTimeout: number;
  readonly settleMode: string;
  readonly socketPath: string;
  private currentUrl = 'about:blank';
  private routes: RouteEntry[] = [];
  private routeClient: DaemonSocketClient | null = null;
  private routeLoopActive = false;
  private listeners: Map<string, Array<(...args: unknown[]) => void>> = new Map();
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
    options: { baseURL?: string; actionTimeout?: number; settleMode?: string }
  ) {
    this.client = client;
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.baseURL = options.baseURL;
    this.defaultTimeout = options.actionTimeout ?? 5000;
    this.settleMode = options.settleMode ?? 'smart';

    this.keyboard = {
      press: async (key: string) => {
        await this.client.send(this.sessionId, 'press', {
          key,
          snap: false,
          strict_settle: false,
          timeout_ms: this.defaultTimeout,
        });
      },
      type: async (text: string, opts?: { delay?: number }) => {
        await this.client.send(this.sessionId, 'keyboard_type', {
          text,
          delay_ms: opts?.delay ?? 0,
        });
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
        await this.client.send(this.sessionId, 'mouse_click_at', {
          x,
          y,
          click_count: opts?.clickCount ?? 1,
          button: opts?.button ?? 'left',
        });
      },
    };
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

  private resolveUrl(target: string): string {
    if (!this.baseURL) return target;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target)) return target;
    return new URL(target, this.baseURL).toString();
  }

  async goto(
    url: string,
    options?: { waitUntil?: 'smart' | 'load' | 'domcontentloaded'; timeout?: number }
  ): Promise<Response | null> {
    await this.syncTelemetryWatermark();
    const resolved = this.resolveUrl(url);
    const resp = await this.client.send(this.sessionId, 'open', {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: options?.timeout ?? 15000,
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    return {
      url: () => this.currentUrl,
      status: () => 200,
      ok: () => true,
      headers: () => ({}),
      text: async () => this.content(),
      json: async () => JSON.parse(await this.content()),
    };
  }

  async reload(options?: {
    waitUntil?: 'smart' | 'load';
    timeout?: number;
  }): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'reload',
      snap: false,
      strict_settle: false,
      timeout_ms: options?.timeout ?? 15000,
    });
    const cap = resp.data?.payload as { url?: string } | undefined;
    if (cap?.url) this.currentUrl = cap.url;
    return null;
  }

  async goBack(options?: TimeoutOption): Promise<Response | null> {
    const resp = await this.client.send(this.sessionId, 'navigate_history', {
      direction: 'back',
      snap: false,
      strict_settle: false,
      timeout_ms: options?.timeout ?? 15000,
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
      timeout_ms: options?.timeout ?? 15000,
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
    const expression =
      typeof fn === 'function'
        ? `(${normalizeFnSource(fn.toString())})(${arg !== undefined ? JSON.stringify(arg) : ''})`
        : arg !== undefined
          ? `(${fn})(${JSON.stringify(arg)})`
          : fn;
    const resp = await this.client.send(this.sessionId, 'eval', { expression });
    return (resp.data?.payload ?? undefined) as R;
  }

  async waitForURL(
    url: string | RegExp | ((url: URL) => boolean),
    options?: TimeoutOption
  ): Promise<void> {
    const timeout = options?.timeout ?? 15000;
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
    await new Promise((r) => setTimeout(r, timeout));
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
        const bodyPreview = k.body_preview != null ? String(k.body_preview) : '';
        const resObj: Response = {
          url: () => reqUrl,
          status: () => status,
          ok: () => status >= 200 && status < 300,
          headers: () => ({}),
          text: async () => bodyPreview,
          json: async () => JSON.parse(bodyPreview || 'null'),
        };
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

  on(event: string, listener: (...args: unknown[]) => void): void {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
  }

  private rootLocator(): LocatorImpl {
    return new LocatorImpl(
      this.client,
      this.sessionId,
      [],
      this.defaultTimeout,
      this.settleMode
    );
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
  private primaryPage: PageImpl;

  constructor(page: PageImpl) {
    this.primaryPage = page;
  }

  async newPage(): Promise<Page> {
    return this.primaryPage;
  }

  pages(): Page[] {
    return [this.primaryPage];
  }

  async close(): Promise<void> {
    await this.primaryPage.cleanup();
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
    const res = await globalThis.fetch(u.toString(), {
      method: options?.method ?? 'GET',
      headers,
      body,
    });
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
