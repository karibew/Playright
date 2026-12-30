import fs from 'node:fs/promises';
import path from 'node:path';
import { APIRequestContextImpl, contextCookieStore } from './apiRequest.ts';
import type { UrlMatcher } from './frame.ts';
import { DaemonSocketClient } from './ipc.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import { matchesStringOrRegexUrl, normalizeFnSource } from './utils.ts';
import type {
  BrowserContext,
  Cookie,
  EngineName,
  Frame,
  Request,
  RequestSizes,
  RequestTiming,
  Response,
  ResponseSecurityDetails,
  ResponseServerAddr,
  Route,
  RouteFulfillOptions,
  ViewportSize,
  Worker,
} from './types.ts';

export const DEFAULT_ACTION_TIMEOUT_MS = 5000;
export const DEFAULT_NAVIGATION_TIMEOUT_MS = 15000;

/** Header helpers shared by requests and responses (names are case-insensitive). */
export function headerHelpers(headers: () => Record<string, string>) {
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
export function headerRecord(raw: unknown): Record<string, string> {
  if (!raw || typeof raw !== 'object') return {};
  return Object.fromEntries(
    Object.entries(raw as Record<string, unknown>).map(([k, v]) => [k.toLowerCase(), String(v)])
  );
}

/**
 * Validates and copies a user-supplied extra HTTP headers map, rejecting non-plain objects,
 * empty header names, and any CR/LF/NUL control characters in header names or values.
 */
export function normalizeExtraHTTPHeaders(
  caller: string,
  headers: Record<string, string>
): Record<string, string> {
  if (!headers || typeof headers !== 'object' || Array.isArray(headers)) {
    throw new TypeError(`${caller}: headers must be a plain object`);
  }
  const copy: Record<string, string> = {};
  for (const [k, v] of Object.entries(headers)) {
    if (k.length === 0 || /[\r\n\0]/.test(k)) {
      throw new Error(
        `${caller}: invalid header name ${JSON.stringify(k)}: must be non-empty and must not contain CR, LF, or NUL characters`
      );
    }
    const val = String(v);
    if (/[\r\n\0]/.test(val)) {
      throw new Error(
        `${caller}: invalid header value for ${JSON.stringify(k)}: must not contain CR, LF, or NUL characters`
      );
    }
    copy[k] = val;
  }
  return copy;
}

const DEFAULT_TIMING: RequestTiming = {
  startTime: -1,
  domainLookupStart: -1,
  domainLookupEnd: -1,
  connectStart: -1,
  secureConnectionStart: -1,
  connectEnd: -1,
  requestStart: -1,
  responseStart: -1,
  responseEnd: -1,
};

function parseTiming(raw: unknown): RequestTiming {
  if (!raw || typeof raw !== 'object') return { ...DEFAULT_TIMING };
  const t = raw as Record<string, unknown>;
  const n = (k: string) => (typeof t[k] === 'number' && Number.isFinite(t[k] as number) ? (t[k] as number) : -1);
  return {
    startTime: n('startTime'),
    domainLookupStart: n('domainLookupStart'),
    domainLookupEnd: n('domainLookupEnd'),
    connectStart: n('connectStart'),
    secureConnectionStart: n('secureConnectionStart'),
    connectEnd: n('connectEnd'),
    requestStart: n('requestStart'),
    responseStart: n('responseStart'),
    responseEnd: n('responseEnd'),
  };
}

function parseSizes(raw: unknown, reqHeaders: Record<string, string>, postData: string | null): RequestSizes {
  if (raw && typeof raw === 'object') {
    const s = raw as Record<string, unknown>;
    const n = (k: string) => (typeof s[k] === 'number' && Number.isFinite(s[k] as number) ? (s[k] as number) : 0);
    return {
      requestBodySize: n('requestBodySize'),
      requestHeadersSize: n('requestHeadersSize'),
      responseBodySize: n('responseBodySize'),
      responseHeadersSize: n('responseHeadersSize'),
    };
  }
  let reqHdrBytes = 0;
  for (const [k, v] of Object.entries(reqHeaders)) reqHdrBytes += k.length + v.length + 4;
  return {
    requestBodySize: postData ? Buffer.byteLength(postData, 'utf8') : 0,
    requestHeadersSize: reqHdrBytes,
    responseBodySize: 0,
    responseHeadersSize: 0,
  };
}

function parseSecurityDetails(raw: unknown): ResponseSecurityDetails | null {
  if (!raw || typeof raw !== 'object') return null;
  const s = raw as Record<string, unknown>;
  const out: ResponseSecurityDetails = {};
  if (typeof s.issuer === 'string') out.issuer = s.issuer;
  if (typeof s.protocol === 'string') out.protocol = s.protocol;
  if (typeof s.subjectName === 'string') out.subjectName = s.subjectName;
  if (typeof s.validFrom === 'number') out.validFrom = s.validFrom;
  if (typeof s.validTo === 'number') out.validTo = s.validTo;
  return Object.keys(out).length > 0 ? out : null;
}

export interface ManagedRequest extends Request {
  /** Internal mutators used by PageImpl to preserve strict `===` identity across network lifecycle events. */
  _updateFromEvent(kind: Record<string, unknown>): void;
  _applyRouteOverrides(overrides: {
    url?: string;
    method?: string;
    headers?: Record<string, string>;
    postData?: string | Uint8Array;
  }): void;
  _setResponse(resp: Response): void;
  _setFailure(err: { errorText: string }): void;
  _setRedirectedFrom(prev: ManagedRequest | null): void;
  _setRedirectedTo(next: ManagedRequest | null): void;
  _setResponseResolver(fn: () => Promise<Response | null>): void;
  _setRefreshHeaders(fn: () => Promise<Record<string, string> | null>): void;
  _setPausedInRoute(paused: boolean): void;
  _markFinished(err: Error | null): void;
  _waitFinished(): Promise<null | Error>;
}

/** A `Request` from its parts; supports mutable lifecycle updates so one object keeps `===` identity. */
export function makeRequest(parts: {
  url: () => string;
  method: () => string;
  headers: () => Record<string, string>;
  postData: () => string | null;
  resourceType: () => string;
  isNavigationRequest?: () => boolean;
  response?: () => Promise<Response | null>;
  failure?: () => { errorText: string } | null;
  resolveFrame?: () => Frame;
  refreshHeaders?: () => Promise<Record<string, string> | null>;
  timing?: RequestTiming;
  sizes?: RequestSizes;
  redirectedFrom?: ManagedRequest | null;
  serviceWorker?: () => Worker | null;
}): ManagedRequest {
  let cachedResponse: Response | null = null;
  let failureVal: { errorText: string } | null = null;
  let hasExplicitFailure = false;
  let redirectedFromReq: ManagedRequest | null = parts.redirectedFrom ?? null;
  let redirectedToReq: ManagedRequest | null = null;
  let timingVal: RequestTiming = parts.timing ? { ...parts.timing } : { ...DEFAULT_TIMING };
  let sizesVal: RequestSizes | null = parts.sizes ? { ...parts.sizes } : null;
  let latestHeaders: Record<string, string> | null = null;
  let wireHeaders: Record<string, string> | null = null;
  let headersSettled = false;
  let pausedInRoute = false;
  let inflightRefresh: Promise<Record<string, string> | null> | null = null;
  let latestPostData: string | null | undefined = undefined;
  let overrideUrl: string | undefined = undefined;
  let overrideMethod: string | undefined = undefined;
  let overrideHeaders: Record<string, string> | undefined = undefined;
  let overridePostData: string | null | undefined = undefined;
  let responseResolver = parts.response ?? (async () => cachedResponse);
  let refreshHeadersFn = parts.refreshHeaders;
  let resolveFinished!: (val: null | Error) => void;
  let isFinished = false;
  const finishedPromise = new Promise<null | Error>((resolve) => {
    resolveFinished = resolve;
  });

  const getUrl = () => overrideUrl ?? parts.url();
  const getMethod = () => overrideMethod ?? parts.method();
  const getHeaders = () =>
    overrideHeaders
      ? { ...(wireHeaders ?? overrideHeaders) }
      : (latestHeaders ?? parts.headers());
  const getPostData = () =>
    overridePostData !== undefined
      ? overridePostData
      : latestPostData !== undefined
        ? latestPostData
        : parts.postData();
  const loadAllHeaders = async (): Promise<Record<string, string>> => {
    if (!headersSettled && !pausedInRoute && refreshHeadersFn) {
      inflightRefresh ??= refreshHeadersFn()
        .catch(() => null)
        .finally(() => {
          inflightRefresh = null;
        });
      const refreshed = await inflightRefresh;
      if (refreshed) {
        headersSettled = true;
        const normalized = headerRecord(refreshed);
        if (Object.keys(normalized).length > 0) {
          wireHeaders = normalized;
          // When route.continue({ headers }) set overrideHeaders, authoritative wire headers
          // MUST replace (not union with) pre-route parts.headers() so deleted headers stay
          // deleted while browser-attached headers (such as Cookie) are preserved.
          latestHeaders = overrideHeaders
            ? normalized
            : { ...(latestHeaders ?? parts.headers()), ...normalized };
        }
      } else if (!pausedInRoute) {
        // Request reached a terminal/aborted/evicted state without extra telemetry;
        // latch so subsequent allHeaders()/headerValue()/headersArray() calls do not re-stall.
        headersSettled = true;
      }
    }
    return { ...getHeaders() };
  };

  const req: ManagedRequest = {
    url: getUrl,
    method: getMethod,
    headers: getHeaders,
    allHeaders: async () => {
      const hdrs = await loadAllHeaders();
      return headerHelpers(() => hdrs).allHeaders();
    },
    headersArray: async () => {
      const hdrs = await loadAllHeaders();
      return headerHelpers(() => hdrs).headersArray();
    },
    headerValue: async (name: string) => {
      const hdrs = await loadAllHeaders();
      return headerHelpers(() => hdrs).headerValue(name);
    },
    headerValues: async (name: string) => {
      const hdrs = await loadAllHeaders();
      return headerHelpers(() => hdrs).headerValues(name);
    },
    postData: getPostData,
    postDataBuffer: () => {
      const data = getPostData();
      return data === null ? null : Buffer.from(data, 'utf8');
    },
    postDataJSON: () => {
      const data = getPostData();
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
    frame: () => {
      if (parts.resolveFrame) return parts.resolveFrame();
      throw new Error('Request is not associated with a Frame');
    },
    redirectedFrom: () => redirectedFromReq,
    redirectedTo: () => redirectedToReq,
    sizes: async () => sizesVal ?? parseSizes(undefined, getHeaders(), getPostData()),
    timing: () => ({ ...timingVal }),
    serviceWorker: parts.serviceWorker ?? (() => null),
    existingResponse: () => cachedResponse,
    response: async () => {
      if (cachedResponse) return cachedResponse;
      return responseResolver();
    },
    failure: () => (hasExplicitFailure ? failureVal : (parts.failure ? parts.failure() : null)),
    _updateFromEvent(kind: Record<string, unknown>) {
      if (typeof kind.url === 'string' && kind.url) overrideUrl = kind.url;
      if (typeof kind.method === 'string' && kind.method) overrideMethod = kind.method;
      const evType = typeof kind.type === 'string' ? kind.type : '';
      const isIncomplete = kind.request_headers_complete === false;
      const isComplete =
        !isIncomplete &&
        (evType === 'http_request' ||
          evType === 'http_failure' ||
          evType === 'request_failed' ||
          (evType === 'request_started' && kind.request_headers_complete === true));
      const hdrs = headerRecord(kind.request_headers);
      if (Object.keys(hdrs).length > 0 && !(headersSettled && !isComplete)) {
        if (isComplete) {
          wireHeaders = hdrs;
        }
        latestHeaders = hdrs;
      }
      if (isComplete) {
        headersSettled = true;
      }
      if (typeof kind.post_data === 'string') latestPostData = kind.post_data;
      if (kind.timing) timingVal = parseTiming(kind.timing);
      if (kind.sizes) sizesVal = parseSizes(kind.sizes, getHeaders(), getPostData());
    },
    _applyRouteOverrides(o: {
      url?: string;
      method?: string;
      headers?: Record<string, string>;
      postData?: string | Uint8Array;
    }) {
      if (o.url !== undefined) overrideUrl = o.url;
      if (o.method !== undefined) overrideMethod = o.method;
      if (o.headers !== undefined) {
        overrideHeaders = headerRecord(o.headers);
        wireHeaders = null;
        headersSettled = false;
      }
      if (o.postData !== undefined) {
        overridePostData =
          typeof o.postData === 'string'
            ? o.postData
            : Buffer.from(o.postData).toString('utf8');
      }
    },
    _setResponse(resp: Response) {
      cachedResponse = resp;
    },
    _setFailure(err: { errorText: string }) {
      hasExplicitFailure = true;
      failureVal = err;
      headersSettled = true;
      if (!isFinished) {
        isFinished = true;
        resolveFinished(new Error(err.errorText));
      }
    },
    _setRedirectedFrom(prev: ManagedRequest | null) {
      redirectedFromReq = prev;
    },
    _setRedirectedTo(next: ManagedRequest | null) {
      redirectedToReq = next;
    },
    _setResponseResolver(fn: () => Promise<Response | null>) {
      responseResolver = fn;
    },
    _setRefreshHeaders(fn: () => Promise<Record<string, string> | null>) {
      refreshHeadersFn ??= fn;
    },
    _setPausedInRoute(paused: boolean) {
      pausedInRoute = paused;
    },
    _markFinished(err: Error | null) {
      if (err !== null) {
        headersSettled = true;
      }
      if (!isFinished) {
        isFinished = true;
        resolveFinished(err);
      }
    },
    _waitFinished: () => finishedPromise,
  };
  return req;
}

/** Response whose body is fetched from the browser on demand. */
export function buildNetworkResponse(
  client: DaemonSocketClient,
  sessionId: string,
  reqUrl: string,
  status: number,
  kind: Record<string, unknown>,
  existingRequest?: ManagedRequest,
  resolveFrame?: () => Frame
): Response {
  const requestId = typeof kind.request_id === 'string' ? kind.request_id : undefined;
  const preview = kind.body_preview != null ? String(kind.body_preview) : undefined;
  let cached: Promise<Uint8Array> | null = null;
  const body = (): Promise<Uint8Array> => {
    cached ??= (async () => {
      if (requestId) {
        const resp = await client.send(sessionId, 'response_body', {
          request_id: requestId,
        });
        const payload = resp.data?.payload as { body?: string; base64?: boolean } | undefined;
        return Buffer.from(payload?.body ?? '', payload?.base64 ? 'base64' : 'utf8');
      }
      if (preview !== undefined) return Buffer.from(preview, 'utf8');
      throw new Error(`Response body for ${reqUrl} is not available on this engine.`);
    })();
    return cached;
  };
  const text = async () => Buffer.from(await body()).toString('utf8');
  const resHeaders = headerRecord(kind.response_headers);
  const method = String(kind.method ?? 'GET');
  const resourceType =
    typeof kind.resource_type === 'string' && kind.resource_type ? kind.resource_type : 'fetch';
  const request: ManagedRequest =
    existingRequest ??
    makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => headerRecord(kind.request_headers),
      postData: () => (typeof kind.post_data === 'string' ? kind.post_data : null),
      resourceType: () => resourceType,
      resolveFrame,
      timing: parseTiming(kind.timing),
      sizes: kind.sizes ? parseSizes(kind.sizes, headerRecord(kind.request_headers), typeof kind.post_data === 'string' ? kind.post_data : null) : undefined,
    });
  request._updateFromEvent(kind);

  const secDetails = parseSecurityDetails(kind.security_details);
  const remoteIp = typeof kind.remote_ip === 'string' && kind.remote_ip ? kind.remote_ip : null;
  const remotePort = typeof kind.remote_port === 'number' && kind.remote_port > 0 ? kind.remote_port : null;
  const serverAddrVal: ResponseServerAddr | null =
    remoteIp && remotePort !== null ? { ipAddress: remoteIp, port: remotePort } : null;
  const fromSw = Boolean(kind.from_service_worker);
  const httpVer =
    typeof kind.http_version === 'string' && kind.http_version ? kind.http_version : 'HTTP/1.1';

  const resObj: Response = {
    url: () => reqUrl,
    status: () => status,
    statusText: () => String(kind.status_text ?? ''),
    ok: () => status === 0 || (status >= 200 && status < 300),
    headers: () => ({ ...resHeaders }),
    ...headerHelpers(() => resHeaders),
    request: () => request,
    frame: () => request.frame(),
    finished: async () => null,
    securityDetails: async () => (secDetails ? { ...secDetails } : null),
    serverAddr: async () => (serverAddrVal ? { ...serverAddrVal } : null),
    fromServiceWorker: () => fromSw,
    httpVersion: async () => httpVer,
    body,
    text,
    json: async () => JSON.parse(await text()),
  };
  request._setResponse(resObj);
  request._markFinished(null);
  return resObj;
}

/** Response describing the main document after a navigation, or `null` for non-HTTP documents. */
export function buildDocumentResponse(
  url: string,
  reported: number | undefined,
  readContent: () => Promise<string>,
  readInnerText: () => Promise<string>,
  resolveFrame?: () => Frame,
  existingRequest?: ManagedRequest,
  refreshResponseHeaders?: () => Promise<Record<string, string> | null>,
  refreshRequestHeaders?: () => Promise<Record<string, string> | null>
): Response | null {
  // An HTTP document always has a response, also when the engine could not read its status
  // in time: report 200 then, as before, rather than hand back `null`.
  if (typeof reported !== 'number' && !/^https?:/i.test(url)) return null;
  const status = typeof reported === 'number' ? reported : 200;
  if (existingRequest && refreshRequestHeaders) {
    existingRequest._setRefreshHeaders(refreshRequestHeaders);
  }
  const request =
    existingRequest ??
    makeRequest({
      url: () => url,
      method: () => 'GET',
      headers: () => ({}),
      postData: () => null,
      resourceType: () => 'document',
      resolveFrame,
      refreshHeaders: refreshRequestHeaders,
    });
  const trackedResp = existingRequest?.existingResponse() ?? null;
  let latestResHeaders: Record<string, string> | null = null;
  let resHeadersSettled = trackedResp !== null && Object.keys(trackedResp.headers()).length > 0;
  let inflightResRefresh: Promise<Record<string, string> | null> | null = null;
  const getHeaders = () => latestResHeaders ?? trackedResp?.headers() ?? {};
  const loadAllResHeaders = async (): Promise<Record<string, string>> => {
    if (!resHeadersSettled && refreshResponseHeaders) {
      inflightResRefresh ??= refreshResponseHeaders()
        .catch(() => null)
        .finally(() => {
          inflightResRefresh = null;
        });
      const refreshed = await inflightResRefresh;
      if (refreshed) {
        resHeadersSettled = true;
        if (Object.keys(refreshed).length > 0) {
          latestResHeaders = { ...getHeaders(), ...refreshed };
        }
      } else {
        // Document telemetry timed out or rolled off the buffer; latch so repeated
        // headerValue()/headersArray() calls do not re-stall 500ms each.
        resHeadersSettled = true;
      }
    }
    return { ...getHeaders() };
  };
  const docResponse: Response = {
    url: () => url,
    status: () => status,
    statusText: () => trackedResp?.statusText() ?? '',
    ok: () => status >= 200 && status < 300,
    headers: getHeaders,
    allHeaders: async () => {
      const hdrs = await loadAllResHeaders();
      return headerHelpers(() => hdrs).allHeaders();
    },
    headersArray: async () => {
      const hdrs = await loadAllResHeaders();
      return headerHelpers(() => hdrs).headersArray();
    },
    headerValue: async (name: string) => {
      const hdrs = await loadAllResHeaders();
      return headerHelpers(() => hdrs).headerValue(name);
    },
    headerValues: async (name: string) => {
      const hdrs = await loadAllResHeaders();
      return headerHelpers(() => hdrs).headerValues(name);
    },
    request: () => request,
    frame: () => request.frame(),
    finished: async () => (trackedResp ? trackedResp.finished() : null),
    securityDetails: async () => (trackedResp ? trackedResp.securityDetails() : null),
    serverAddr: async () => (trackedResp ? trackedResp.serverAddr() : null),
    fromServiceWorker: () => trackedResp?.fromServiceWorker() ?? false,
    httpVersion: async () => (trackedResp ? trackedResp.httpVersion() : 'HTTP/1.1'),
    body: async () => Buffer.from(await readContent(), 'utf8'),
    text: readContent,
    // A JSON document is shown by the browser inside its own markup: parse what it shows.
    json: async () => {
      const html = await readContent();
      try {
        return JSON.parse(html);
      } catch {
        return JSON.parse(await readInnerText());
      }
    },
  };
  if (!trackedResp) {
    request._setResponse(docResponse);
    request._markFinished(null);
  }
  return docResponse;
}

/** Playwright's `route.abort()` codes, as the engines name them. */
export const ABORT_REASONS: Record<string, string> = {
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

export function abortReason(errorCode: string | undefined): string {
  const reason = ABORT_REASONS[(errorCode ?? 'failed').toLowerCase()];
  if (!reason) throw new Error(`Invalid error code: ${errorCode}`);
  return reason;
}

export interface RouteEntry {
  matcher: UrlMatcher;
  cdpPattern: string;
  handler: (route: Route, request: Request) => Promise<void> | void;
  remainingTimes?: number;
  onExhausted?: () => void;
  onExhaustedAfter?: () => Promise<void> | void;
}

export interface InterceptPayload {
  intercept_id: string;
  url: string;
  method: string;
  resource_type: string;
  headers: Record<string, string>;
  post_data?: string | null;
  request_id?: string | null;
  frame_id?: string | null;
  frame_url?: string | null;
}

export interface RouteDispatchContext {
  routeClient: DaemonSocketClient;
  socketPath: string;
  sessionId: string;
  browserContext: BrowserContext & { engineName: EngineName };
  handlerChain: (url: string) => RouteEntry[];
  resolveRequest?: (payload: InterceptPayload, fallback: () => ManagedRequest) => ManagedRequest;
  resolveFrame?: (frameId?: string | null, frameUrl?: string | null) => Frame;
}

/** Dispatches a single intercepted request through the page + context route handler chain. */
export function dispatchRouteIntercept(
  ctx: RouteDispatchContext,
  payload: InterceptPayload
): void {
  let resolved = false;
  // Overrides from `route.fallback()`, seen by the next handlers and applied on continue.
  let overrides: {
    url?: string;
    method?: string;
    headers?: Record<string, string>;
    postData?: string | Uint8Array;
  } = {};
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
  const makeFallbackReq = () =>
    makeRequest({
      url: () => overrides.url ?? payload.url,
      method: () => overrides.method ?? payload.method,
      headers: () => headerRecord(overrides.headers ?? payload.headers ?? {}),
      postData: postDataText,
      resourceType: () => (payload.resource_type || 'other').toLowerCase(),
      resolveFrame: ctx.resolveFrame
        ? () => ctx.resolveFrame!(payload.frame_id, payload.frame_url)
        : undefined,
    });
  const reqObj: ManagedRequest = ctx.resolveRequest
    ? ctx.resolveRequest(payload, makeFallbackReq)
    : makeFallbackReq();

  const routeObj: Route = {
    request: () => reqObj,
    fetch: async (opts) => {
      assertSupportedOptions('route.fetch', opts);
      // Not `context.request`: its cookie lookups go through this page's session, which
      // is busy with the navigation waiting for this very request (a deadlock until the
      // navigation gives up). Chromium hands the intercepted request with the cookies it
      // sends; WebKit's interception does not see them, so they are read there. Cookies
      // the response sets are stored once the handler is done.
      const contextStore = contextCookieStore(ctx.browserContext);
      const sentCookies = Object.keys(reqObj.headers()).some((k) => k.toLowerCase() === 'cookie');
      const fetcher = new APIRequestContextImpl({
        cookies: {
          headerFor: async (url) => {
            if (
              sentCookies ||
              (ctx.browserContext.engineName !== 'webkit' &&
                ctx.browserContext.engineName !== 'ios-safari')
            ) {
              return undefined;
            }
            // Use a dedicated socket so cookie lookup never blocks behind an in-flight
            // `page.evaluate()` / navigation on `primaryPage.client`.
            const sock = new DaemonSocketClient(ctx.socketPath);
            try {
              const resp = await sock.send(ctx.sessionId, 'context_get_cookies', {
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
      assertSupportedOptions('route.fallback', opts);
      if (resolved || stepDone) throw new Error('Route is already handled!');
      overrides = { ...overrides, ...(opts ?? {}) };
      reqObj._applyRouteOverrides(overrides);
      markHandled(false);
    },
    fulfill: async (opts?: RouteFulfillOptions) => {
      assertSupportedOptions('route.fulfill', opts);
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
        ? Object.fromEntries(
            Object.entries(opts.headers).map(([k, v]) => [k.toLowerCase(), String(v)])
          )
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
      await ctx.routeClient.send(ctx.sessionId, 'resolve_route_intercept', {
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
      await ctx.routeClient.send(ctx.sessionId, 'resolve_route_intercept', {
        intercept_id: payload.intercept_id,
        resolution: {
          resolution: 'abort',
          error_reason: reason,
        },
      });
      reqObj._markFinished(new Error(reason));
    },
    continue: async (opts) => {
      assertSupportedOptions('route.continue', opts);
      markHandled(true);
      opts = { ...overrides, ...(opts ?? {}) };
      reqObj._applyRouteOverrides(opts);
      const postDataBase64 =
        opts?.postData !== undefined
          ? opts.postData instanceof Uint8Array
            ? Buffer.from(opts.postData).toString('base64')
            : Buffer.from(opts.postData, 'utf8').toString('base64')
          : undefined;
      await ctx.routeClient.send(ctx.sessionId, 'resolve_route_intercept', {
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
    const postSyncs: Array<() => Promise<void> | void> = [];
    reqObj._setPausedInRoute(true);
    try {
      // Page routes before context routes, the latest registered first; a handler that
      // calls `route.fallback()` passes the request on to the next one, as in Playwright.
      for (const entry of ctx.handlerChain(payload.url)) {
        if (entry.remainingTimes !== undefined) {
          if (entry.remainingTimes <= 0) continue;
          entry.remainingTimes -= 1;
          if (entry.remainingTimes === 0) {
            entry.onExhausted?.();
            if (entry.onExhaustedAfter) postSyncs.push(entry.onExhaustedAfter);
          }
        }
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
    } finally {
      reqObj._setPausedInRoute(false);
      for (const sync of postSyncs) {
        try {
          await sync();
        } catch {
          // Ignore sync failure when session or socket is closing
        }
      }
    }
  })();
}

export function safeUrlPredicate(url: string, predicate: (url: URL) => boolean): boolean {
  try {
    return predicate(new URL(url));
  } catch {
    return false;
  }
}

export function matchesUrlPattern(url: string, pattern: UrlMatcher): boolean {
  if (typeof pattern === 'function') return safeUrlPredicate(url, pattern);
  return matchesStringOrRegexUrl(url, pattern);
}

/** A RegExp or a predicate intercepts everything; the handler chain filters in JS. */
export function toCdpFetchPattern(pattern: UrlMatcher): string {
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
export function sameUrlMatcher(a: UrlMatcher, b: UrlMatcher): boolean {
  if (a instanceof RegExp && b instanceof RegExp) return a.source === b.source && a.flags === b.flags;
  return a === b;
}

export async function resolveInitScriptSource<Arg = unknown>(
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

export function isNavInterruptedError(err: unknown): boolean {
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
export function pageErrorFrom(description: string): Error {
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
