import fs from 'node:fs/promises';
import https from 'node:https';
import path from 'node:path';
import zlib from 'node:zlib';
import { instrumentApi } from './apiCall.ts';
import { CookieJar } from './cookieJar.ts';
import { TimeoutError } from './ipc.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import type {
  AddCookieInput,
  APIRequestContext,
  APIRequestNewContextOptions,
  APIRequestOptions,
  APIResponse,
  Cookie,
  StorageState,
  StorageStateOptions,
} from './types.ts';

const REDIRECT_STATUSES = [301, 302, 303, 307, 308];

function removeHeader(headers: Record<string, string>, name: string): void {
  const lower = name.toLowerCase();
  for (const k of Object.keys(headers)) {
    if (k.toLowerCase() === lower) delete headers[k];
  }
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

/** Structural subset of `BrowserContext` needed by `contextCookieStore`. */
export interface BrowserCookieContextLike {
  cookies(urls?: string | string[]): Promise<Cookie[]>;
  addCookies(cookies: AddCookieInput[]): Promise<void>;
  storageState(options?: StorageStateOptions): Promise<StorageState>;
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
export function contextCookieStore(context: BrowserCookieContextLike): RequestCookieStore {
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
        if (signal?.aborted) throw new TimeoutError(`Request timed out after ${timeout}ms`);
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
    let bodyBytes: Buffer;
    try {
      bodyBytes = Buffer.from(await res.arrayBuffer());
    } catch (err) {
      if (signal?.aborted) throw new TimeoutError(`Request timed out after ${timeout}ms`);
      throw err;
    }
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

instrumentApi(APIRequestContextImpl.prototype, 'apiRequestContext');

export async function createStandaloneRequestContext(
  options: APIRequestNewContextOptions = {}
): Promise<APIRequestContext> {
  assertSupportedOptions('request.newContext', options);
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
