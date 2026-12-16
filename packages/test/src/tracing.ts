import { createHash, randomUUID } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {
  addApiCallObserver,
  removeApiCallObserver,
  type ApiCallEvent,
  type ApiCallObserver,
} from './apiCall.ts';
import { createZipArchive } from './har.ts';
import type {
  ConsoleMessage,
  EngineName,
  Request,
  Response,
  TraceBoundingBox,
  Tracing,
  TracingGroupOptions,
  TracingStartChunkOptions,
  TracingStartOptions,
  TracingStopOptions,
  ViewportSize,
} from './types.ts';

export interface TracingPageHandle {
  sessionId: string;
  url(): string;
  viewportSize(): ViewportSize | null;
  isClosed(): boolean;
  captureTraceScreenshot(): Promise<Buffer | null>;
  captureTraceHtml(): Promise<string | null>;
  flushTelemetryForTrace(): Promise<void>;
}

export interface TracingContextHost {
  engineName: EngineName;
  pagesForTrace(): TracingPageHandle[];
  ownsTarget(target: unknown): boolean;
  pageIdForTarget(target: unknown): string | undefined;
  subscribeTraceEvents(handlers: {
    onConsole: (msg: ConsoleMessage) => void;
    onPageError: (err: Error) => void;
    onResponse: (res: Response) => void;
    onRequestFailed: (req: Request) => void;
  }): () => void;
}

interface StackFrame {
  file: string;
  line: number;
  column: number;
  function?: string;
}

interface TraceChunkState {
  name?: string;
  title?: string;
  wallTime: number;
  monotonicTime: number;
  traceEvents: Array<Record<string, unknown>>;
  networkEvents: Array<Record<string, unknown>>;
  resources: Map<string, Buffer>;
  resourceBytes: number;
  sourceFiles: Set<string>;
  groupStack: string[];
  screenshotCount: number;
  snapshotCount: number;
  lastCaptureAt: number;
}

const CAPTURE_METHODS = new Set([
  'page.goto',
  'page.reload',
  'page.goBack',
  'page.goForward',
  'page.setContent',
  'page.setViewportSize',
  'page.fill',
  'page.dragAndDrop',
  'locator.click',
  'locator.dblclick',
  'locator.fill',
  'locator.clear',
  'locator.press',
  'locator.pressSequentially',
  'locator.selectOption',
  'locator.check',
  'locator.uncheck',
  'locator.setChecked',
  'locator.hover',
  'locator.tap',
  'locator.dragTo',
  'locator.setInputFiles',
  'frame.goto',
]);

const MAX_SOURCE_FILE_BYTES = 2 * 1024 * 1024;
const MAX_SNAPSHOT_HTML_BYTES = 512 * 1024;
const MAX_DOM_SNIPPET_CHARS = 1024;
const MAX_SNAPSHOT_DOM_PREVIEW_CHARS = 2048;
const MAX_ARIA_SNAPSHOT_CHARS = 2048;
const MAX_TRACE_SCREENSHOTS = 100;
const MAX_TRACE_SNAPSHOTS = 100;
const MAX_TRACE_RESOURCE_BYTES = 64 * 1024 * 1024;
const CAPTURE_THROTTLE_MS = 100;
const CAPTURE_FLUSH_TIMEOUT_MS = 2500;
const LOCATOR_PROBE_TIMEOUT_MS = 400;

const LOCATOR_BRAND = Symbol.for('playright.LocatorImpl');

interface LocatorTargetLike {
  readonly chain: unknown;
  readonly sessionId: string;
  readonly client: {
    send(
      sessionId: string,
      command: string,
      params?: Record<string, unknown>
    ): Promise<{ data?: { payload?: unknown } }>;
  };
  describe?: () => string;
}

interface ActionProbeResult {
  box?: TraceBoundingBox;
  domSnippet?: string;
  ariaSnapshot?: string;
}

function asLocatorTarget(target: unknown): LocatorTargetLike | null {
  if (typeof target !== 'object' || target === null) return null;
  const rec = target as Record<string | symbol, unknown>;
  if (rec[LOCATOR_BRAND] !== true) return null;
  if (
    typeof rec.sessionId === 'string' &&
    rec.chain !== undefined &&
    typeof rec.client === 'object' &&
    rec.client !== null &&
    typeof (rec.client as { send?: unknown }).send === 'function'
  ) {
    return target as LocatorTargetLike;
  }
  return null;
}

function normalizeBoundingBox(raw: unknown): TraceBoundingBox | undefined {
  if (typeof raw !== 'object' || raw === null) return undefined;
  const r = raw as Record<string, unknown>;
  if (
    typeof r.x !== 'number' ||
    typeof r.y !== 'number' ||
    typeof r.width !== 'number' ||
    typeof r.height !== 'number'
  ) {
    return undefined;
  }
  if (
    !Number.isFinite(r.x) ||
    !Number.isFinite(r.y) ||
    !Number.isFinite(r.width) ||
    !Number.isFinite(r.height) ||
    r.width <= 0 ||
    r.height <= 0
  ) {
    return undefined;
  }
  return {
    x: Math.round(r.x * 100) / 100,
    y: Math.round(r.y * 100) / 100,
    width: Math.round(r.width * 100) / 100,
    height: Math.round(r.height * 100) / 100,
  };
}

const SENSITIVE_HEADER_NAMES = new Set([
  'authorization',
  'cookie',
  'set-cookie',
  'proxy-authorization',
  'x-api-key',
  'x-auth-token',
  'x-csrf-token',
]);

const SENSITIVE_QUERY_KEYS = new Set([
  'token',
  'code',
  'secret',
  'password',
  'passwd',
  'pwd',
  'key',
  'api_key',
  'apikey',
  'access_token',
  'id_token',
  'refresh_token',
  'auth',
  'jwt',
  'session',
  'session_id',
  'client_secret',
  'private_key',
  'signature',
  'sig',
  'x-api-key',
]);

const SENSITIVE_INPUT_RE = /password|passwd|secret|token|otp|pin|passcode|api[_-]?key|cvv|ssn/i;

function isSensitiveParamKey(key: string): boolean {
  const lower = key.toLowerCase();
  return SENSITIVE_QUERY_KEYS.has(lower) || SENSITIVE_INPUT_RE.test(lower);
}

function redactFragmentParams(hash: string): string {
  if (!hash || hash.length <= 1) return hash;
  const body = hash.slice(1);
  if (!body.includes('=')) {
    return redactSecrets(hash);
  }
  const parts = body.split('&');
  let changed = false;
  const redacted = parts.map((part) => {
    const eq = part.indexOf('=');
    if (eq <= 0) return part;
    const key = part.slice(0, eq);
    if (isSensitiveParamKey(key)) {
      changed = true;
      return `${key}=REDACTED`;
    }
    return part;
  });
  return changed ? `#${redacted.join('&')}` : hash;
}

function redactUrl(rawUrl: string): string {
  if (!rawUrl) return rawUrl;
  try {
    const u = new URL(rawUrl);
    let changed = false;
    if (u.username || u.password) {
      u.username = 'REDACTED';
      u.password = '';
      changed = true;
    }
    for (const key of [...u.searchParams.keys()]) {
      if (isSensitiveParamKey(key)) {
        u.searchParams.set(key, 'REDACTED');
        changed = true;
      }
    }
    if (u.hash) {
      const nextHash = redactFragmentParams(u.hash);
      if (nextHash !== u.hash) {
        u.hash = nextHash;
        changed = true;
      }
    }
    return changed ? u.toString() : rawUrl;
  } catch {
    return redactSecrets(rawUrl);
  }
}

function redactSecrets(input: string): string {
  if (!input) return input;
  let out = input;
  // URL userinfo credentials
  out = out.replace(/(\bhttps?:\/\/)([^/\s:@]+):([^/\s@]+)@/gi, '$1REDACTED@');
  // JWT tokens (header.payload.signature)
  out = out.replace(/\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b/g, '[REDACTED_JWT]');
  // Bearer / Basic authorization tokens
  out = out.replace(/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}/gi, '$1 [REDACTED]');
  // PEM private key blocks
  out = out.replace(
    /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g,
    '[REDACTED_PRIVATE_KEY]'
  );
  // Known API key formats (Stripe, GitHub, AWS, Google, Slack, OpenAI/Anthropic)
  out = out.replace(/\b(?:[spr]k_(?:live|test)_[0-9A-Za-z]{12,}|whsec_[0-9A-Za-z]{12,})\b/g, '[REDACTED_KEY]');
  out = out.replace(/\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b/g, '[REDACTED_KEY]');
  out = out.replace(/\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/g, '[REDACTED_KEY]');
  out = out.replace(/\bAIza[0-9A-Za-z_-]{35}\b/g, '[REDACTED_KEY]');
  out = out.replace(/\bxox[baprs]-[0-9A-Za-z-]{10,}\b/g, '[REDACTED_KEY]');
  out = out.replace(/\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b/g, '[REDACTED_KEY]');
  // Sensitive HTTP header lines
  out = out.replace(
    /\b(Authorization|Cookie|Set-Cookie|Proxy-Authorization|X-API-Key|X-Auth-Token)\s*:\s*([^\r\n]+)/gi,
    '$1: [REDACTED]'
  );
  // Sensitive query/fragment parameters in embedded URLs
  out = out.replace(
    /([?&#])(token|access_token|id_token|refresh_token|api_key|apikey|secret|password|passwd|pwd|auth|jwt|client_secret|private_key|session_id|key)=([^&#\s"'<>]+)/gi,
    '$1$2=REDACTED'
  );
  // JSON / key-value password or token literals
  out = out.replace(
    /("(?:password|passwd|pwd|secret|token|apiKey|api_key|accessToken|access_token|clientSecret|privateKey|authorization|cookie)"\s*:\s*")([^"]*)(")/gi,
    '$1[REDACTED]$3'
  );
  // Password input HTML value attributes (both attribute orders)
  out = out.replace(
    /(<input\b[^>]*\btype\s*=\s*["']?password["']?[^>]*\bvalue\s*=\s*)(["'])[^"']*\2/gi,
    '$1$2[REDACTED]$2'
  );
  out = out.replace(
    /(<input\b[^>]*\bvalue\s*=\s*)(["'])[^"']*\2([^>]*\btype\s*=\s*["']?password["']?)/gi,
    '$1$2[REDACTED]$2$3'
  );
  return out;
}

function truncateRedacted(input: string, maxChars: number): string {
  const redacted = redactSecrets(input);
  return redacted.length > maxChars ? `${redacted.slice(0, maxChars)}…` : redacted;
}

function addChunkResource(chunk: TraceChunkState, key: string, data: Buffer): boolean {
  if (chunk.resources.has(key)) return true;
  if (chunk.resourceBytes + data.length > MAX_TRACE_RESOURCE_BYTES) return false;
  chunk.resources.set(key, data);
  chunk.resourceBytes += data.length;
  return true;
}

const VOID_HTML_TAGS = new Set([
  'AREA',
  'BASE',
  'BR',
  'COL',
  'EMBED',
  'HR',
  'IMG',
  'INPUT',
  'LINK',
  'META',
  'PARAM',
  'SOURCE',
  'TRACK',
  'WBR',
]);

/**
 * Converts HTML markup into a Playwright Trace Viewer v7 DOM tuple tree
 * (`[TAG, { attrs }, ...children]`) with bounded node count and safe fallback.
 */
function htmlToSnapshotTuple(html: string): unknown {
  type TupleNode = [string, Record<string, string>, ...unknown[]];
  const root: TupleNode = ['HTML', {}];
  const stack: TupleNode[] = [root];
  const tagRe = /<!--[\s\S]*?-->|<\/([A-Za-z][A-Za-z0-9:-]*)\s*>|<([A-Za-z][A-Za-z0-9:-]*)((?:\s+[^<>'"=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*(\/?)>/g;
  const attrRe = /([^\s=/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
  const MAX_NODES = 2000;
  let nodes = 0;
  let lastIdx = 0;
  let match: RegExpExecArray | null;
  let sawHtmlRoot = false;

  while ((match = tagRe.exec(html)) !== null && nodes < MAX_NODES) {
    if (match.index > lastIdx) {
      const text = html.slice(lastIdx, match.index);
      if (text.trim()) {
        stack[stack.length - 1].push(text.length > 2000 ? text.slice(0, 2000) : text);
      }
    }
    lastIdx = tagRe.lastIndex;

    const full = match[0];
    if (full.startsWith('<!--')) continue;

    const closeTag = match[1];
    if (closeTag) {
      const upper = closeTag.toUpperCase();
      for (let i = stack.length - 1; i >= 1; i--) {
        if (stack[i][0] === upper) {
          stack.length = i;
          break;
        }
      }
      continue;
    }

    const openTag = match[2]?.toUpperCase();
    if (!openTag) continue;
    const rawAttrs = match[3] ?? '';
    const selfClosing = match[4] === '/' || VOID_HTML_TAGS.has(openTag);
    const attrs: Record<string, string> = {};
    if (rawAttrs) {
      attrRe.lastIndex = 0;
      let am: RegExpExecArray | null;
      while ((am = attrRe.exec(rawAttrs)) !== null) {
        const k = am[1];
        if (!k || k === '/') continue;
        attrs[k] = am[2] ?? am[3] ?? am[4] ?? '';
      }
    }

    if (openTag === 'HTML' && !sawHtmlRoot) {
      sawHtmlRoot = true;
      root[1] = attrs;
      continue;
    }

    const node: TupleNode = [openTag, attrs];
    stack[stack.length - 1].push(node);
    nodes++;
    if (!selfClosing && stack.length < 64) {
      stack.push(node);
    }
  }

  if (lastIdx < html.length && nodes < MAX_NODES) {
    const tail = html.slice(lastIdx);
    if (tail.trim()) {
      stack[stack.length - 1].push(tail.length > 2000 ? tail.slice(0, 2000) : tail);
    }
  }

  if (root.length <= 2) {
    return ['HTML', {}, html];
  }
  return root;
}

function sha1Hex(data: Buffer | string): string {
  return createHash('sha1').update(data).digest('hex');
}

function detectImageExt(buf: Buffer): 'jpeg' | 'png' | 'webp' {
  if (buf.length >= 4 && buf[0] === 0x89 && buf[1] === 0x50 && buf[2] === 0x4e && buf[3] === 0x47) {
    return 'png';
  }
  if (
    buf.length >= 12 &&
    buf[0] === 0x52 &&
    buf[1] === 0x49 &&
    buf[2] === 0x46 &&
    buf[3] === 0x46 &&
    buf[8] === 0x57 &&
    buf[9] === 0x45 &&
    buf[10] === 0x42 &&
    buf[11] === 0x50
  ) {
    return 'webp';
  }
  return 'jpeg';
}

function parseStackFrames(stack: string | undefined): StackFrame[] {
  if (!stack) return [];
  const frames: StackFrame[] = [];
  for (const rawLine of stack.split('\n')) {
    const line = rawLine.trim();
    if (!line.startsWith('at ')) continue;
    // Skip internal SDK / node frames when possible, keep user spec frames.
    if (
      line.includes('node:internal/') ||
      line.includes('/packages/test/src/') ||
      line.includes('/packages/test/dist/')
    ) {
      continue;
    }
    let fnName: string | undefined;
    let locPart = line.slice(3).trim();
    const parenIdx = locPart.lastIndexOf('(');
    if (parenIdx >= 0 && locPart.endsWith(')')) {
      fnName = locPart.slice(0, parenIdx).trim() || undefined;
      locPart = locPart.slice(parenIdx + 1, -1).trim();
    }
    if (locPart.startsWith('file://')) {
      try {
        locPart = new URL(locPart).pathname;
      } catch {
        // Keep raw
      }
    }
    const m = locPart.match(/^(.*?):(\d+):(\d+)$/);
    if (!m) continue;
    const filePath = m[1].split('?')[0];
    if (!filePath || filePath.startsWith('node:')) continue;
    frames.push({
      file: filePath,
      line: Number(m[2]),
      column: Number(m[3]),
      ...(fnName ? { function: fnName } : {}),
    });
    if (frames.length >= 15) break;
  }
  return frames;
}

function splitApiName(apiName: string): { cls: string; method: string } {
  const dot = apiName.indexOf('.');
  if (dot < 0) return { cls: 'Tracing', method: apiName };
  const prefix = apiName.slice(0, dot);
  const method = apiName.slice(dot + 1);
  const cls = prefix.length > 0 ? prefix[0].toUpperCase() + prefix.slice(1) : 'Page';
  return { cls, method };
}

function sanitizeParamValue(val: unknown, depth = 0): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === 'boolean' || typeof val === 'number') return val;
  if (typeof val === 'string') {
    const redacted = redactSecrets(val);
    return redacted.length > 500 ? `${redacted.slice(0, 500)}…` : redacted;
  }
  if (val instanceof RegExp) return val.toString();
  if (typeof val === 'function') return '[Function]';
  if (Buffer.isBuffer(val) || ArrayBuffer.isView(val)) {
    return `[Buffer ${val.byteLength} bytes]`;
  }
  if (depth >= 2) return '[Object]';
  if (Array.isArray(val)) {
    return val.slice(0, 10).map((item) => sanitizeParamValue(item, depth + 1));
  }
  if (typeof val === 'object') {
    const out: Record<string, unknown> = {};
    let count = 0;
    for (const [k, v] of Object.entries(val as Record<string, unknown>)) {
      if (count >= 12) break;
      if (v === undefined || typeof v === 'function') continue;
      out[k] = sanitizeParamValue(v, depth + 1);
      count++;
    }
    return out;
  }
  return String(val);
}

function buildActionParams(ev: ApiCallEvent): Record<string, unknown> {
  const params: Record<string, unknown> = {};
  if (ev.locator) {
    params.selector = ev.locator;
  }
  const args = ev.args;
  if (!args || args.length === 0) return params;

  const { method } = splitApiName(ev.name);
  if (method === 'goto' && typeof args[0] === 'string') {
    params.url = redactUrl(args[0]);
    if (args[1] && typeof args[1] === 'object') {
      Object.assign(params, sanitizeParamValue(args[1]));
    }
    return params;
  }
  if ((method === 'fill' || method === 'pressSequentially') && typeof args[0] === 'string') {
    if (ev.name === 'page.fill' && typeof args[1] === 'string') {
      params.selector = args[0];
      params.value = SENSITIVE_INPUT_RE.test(args[0])
        ? '[REDACTED]'
        : sanitizeParamValue(args[1]);
    } else {
      const targetDesc = ev.locator ?? '';
      params.value = SENSITIVE_INPUT_RE.test(targetDesc)
        ? '[REDACTED]'
        : sanitizeParamValue(args[0]);
    }
    return params;
  }
  if (method === 'press' && typeof args[0] === 'string') {
    params.key = args[0];
    return params;
  }
  if (method === 'waitForTimeout' && typeof args[0] === 'number') {
    params.timeout = args[0];
    return params;
  }
  if (method === 'setViewportSize' && args[0] && typeof args[0] === 'object') {
    params.viewport = sanitizeParamValue(args[0]);
    return params;
  }
  if (method === 'evaluate') {
    params.expression =
      typeof args[0] === 'function'
        ? sanitizeParamValue(args[0].toString())
        : sanitizeParamValue(args[0]);
    return params;
  }
  if (args.length === 1 && typeof args[0] === 'object' && args[0] !== null && !Array.isArray(args[0]) && !(args[0] instanceof RegExp)) {
    Object.assign(params, sanitizeParamValue(args[0]));
  } else if (args.length > 0) {
    const cleaned = args
      .slice(0, 4)
      .map((a) => sanitizeParamValue(a))
      .filter((a) => a !== undefined);
    if (cleaned.length > 0) params.args = cleaned;
  }
  return params;
}

function serializeError(err: unknown): { name: string; message: string; stack?: string } {
  if (err instanceof Error) {
    return {
      name: err.name || 'Error',
      message: redactSecrets(err.message || String(err)),
      ...(err.stack ? { stack: redactSecrets(err.stack) } : {}),
    };
  }
  return {
    name: 'Error',
    message: redactSecrets(String(err)),
  };
}

function headersRecordToArray(record: Record<string, string>): Array<{ name: string; value: string }> {
  return Object.entries(record).map(([name, value]) => ({
    name,
    value: SENSITIVE_HEADER_NAMES.has(name.toLowerCase()) ? '[REDACTED]' : String(value),
  }));
}

function parseQueryParams(rawUrl: string): Array<{ name: string; value: string }> {
  try {
    const u = new URL(rawUrl);
    const out: Array<{ name: string; value: string }> = [];
    u.searchParams.forEach((value, name) => {
      out.push({
        name,
        value: isSensitiveParamKey(name) ? '[REDACTED]' : value,
      });
    });
    return out;
  } catch {
    return [];
  }
}

async function atomicWriteFile(targetPath: string, data: Buffer): Promise<void> {
  const resolved = path.resolve(targetPath);
  const dir = path.dirname(resolved);
  await fs.mkdir(dir, { recursive: true });
  const tmpPath = path.join(dir, `${path.basename(resolved)}.playright-${process.pid}-${randomUUID()}.tmp`);
  try {
    await fs.writeFile(tmpPath, data, { mode: 0o600 });
    await fs.chmod(tmpPath, 0o600).catch(() => undefined);
    await fs.rename(tmpPath, resolved);
  } catch (err) {
    await fs.unlink(tmpPath).catch(() => undefined);
    throw err;
  }
}

export class TracingImpl implements Tracing {
  private readonly host: TracingContextHost;
  private started = false;
  private captureScreenshots = false;
  private captureSnapshots = false;
  private captureSources = false;
  private chunk: TraceChunkState | null = null;
  private groupSeq = 1;
  private unsubscribeContextEvents: (() => void) | null = null;
  private readonly pendingCaptures: Set<Promise<void>> = new Set();
  private readonly activeCallIds: Map<
    string,
    { pageId: string; apiName: string; probe?: Promise<ActionProbeResult> }
  > = new Map();

  private readonly apiObserver: ApiCallObserver = {
    onBefore: (ev: ApiCallEvent) => {
      this.handleApiBefore(ev);
    },
    onAfter: (ev: ApiCallEvent, endTime: number, error?: unknown) => {
      this.handleApiAfter(ev, endTime, error);
    },
  };

  constructor(host: TracingContextHost) {
    this.host = host;
  }

  isActive(): boolean {
    return this.started;
  }

  async start(options?: TracingStartOptions): Promise<void> {
    if (this.started) {
      throw new Error('Tracing has been already started');
    }
    this.started = true;
    this.captureScreenshots = Boolean(options?.screenshots);
    this.captureSnapshots = Boolean(options?.snapshots);
    this.captureSources = Boolean(options?.sources);

    this.subscribeAll();
    this.beginChunk({ name: options?.name, title: options?.title });
  }

  async startChunk(options?: TracingStartChunkOptions): Promise<void> {
    if (!this.started) {
      throw new Error('Must start tracing before starting a new chunk');
    }
    this.beginChunk(options);
  }

  async stopChunk(options?: TracingStopOptions): Promise<void> {
    if (!this.started) {
      throw new Error('Tracing is not started');
    }
    const chunk = this.chunk;
    if (!chunk) {
      return;
    }
    if (options?.path) {
      await this.flushAndWriteChunk(chunk, options.path);
    }
    this.chunk = null;
    this.activeCallIds.clear();
  }

  async stop(options?: TracingStopOptions): Promise<void> {
    if (!this.started) {
      return;
    }
    try {
      if (this.chunk && options?.path) {
        await this.flushAndWriteChunk(this.chunk, options.path);
      }
    } finally {
      this.chunk = null;
      this.activeCallIds.clear();
      this.started = false;
      this.unsubscribeAll();
    }
  }

  async group(name: string, options?: TracingGroupOptions): Promise<void> {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    const callId = `group@${this.groupSeq++}`;
    const parentId = chunk.groupStack.length > 0 ? chunk.groupStack[chunk.groupStack.length - 1] : undefined;
    const stack: StackFrame[] = options?.location
      ? [
          {
            file: options.location.file,
            line: options.location.line ?? 1,
            column: options.location.column ?? 1,
          },
        ]
      : parseStackFrames(new Error().stack);
    if (this.captureSources) {
      for (const f of stack) chunk.sourceFiles.add(f.file);
    }
    chunk.groupStack.push(callId);
    chunk.traceEvents.push({
      type: 'before',
      callId,
      ...(parentId ? { parentId } : {}),
      startTime: performance.now(),
      class: 'Tracing',
      method: 'tracingGroup',
      apiName: name,
      title: name,
      params: {},
      ...(stack.length > 0 ? { stack } : {}),
    });
  }

  async groupEnd(): Promise<void> {
    const chunk = this.chunk;
    if (!this.started || !chunk || chunk.groupStack.length === 0) return;
    const callId = chunk.groupStack.pop()!;
    chunk.traceEvents.push({
      type: 'after',
      callId,
      endTime: performance.now(),
    });
  }

  /** Internal cleanup when the owning BrowserContext closes. */
  dispose(): void {
    this.chunk = null;
    this.activeCallIds.clear();
    this.started = false;
    this.unsubscribeAll();
  }

  private beginChunk(options?: TracingStartChunkOptions): void {
    const pages = this.host.pagesForTrace();
    const viewport = pages[0]?.viewportSize() ?? { width: 1280, height: 720 };
    const wallTime = Date.now();
    const monotonicTime = performance.now();

    const headerEvent: Record<string, unknown> = {
      type: 'context-options',
      version: 7,
      origin: 'library',
      browserName: this.host.engineName,
      platform: process.platform,
      wallTime,
      monotonicTime,
      sdkLanguage: 'javascript',
      ...(options?.title ? { title: options.title } : {}),
      options: {
        viewport,
      },
    };

    this.chunk = {
      name: options?.name,
      title: options?.title,
      wallTime,
      monotonicTime,
      traceEvents: [headerEvent],
      networkEvents: [],
      resources: new Map(),
      resourceBytes: 0,
      sourceFiles: new Set(),
      groupStack: [],
      screenshotCount: 0,
      snapshotCount: 0,
      lastCaptureAt: 0,
    };
    this.activeCallIds.clear();
  }

  private subscribeAll(): void {
    addApiCallObserver(this.apiObserver);
    this.unsubscribeContextEvents = this.host.subscribeTraceEvents({
      onConsole: (msg) => this.recordConsole(msg),
      onPageError: (err) => this.recordPageError(err),
      onResponse: (res) => this.recordResponse(res),
      onRequestFailed: (req) => this.recordRequestFailed(req),
    });
  }

  private unsubscribeAll(): void {
    removeApiCallObserver(this.apiObserver);
    if (this.unsubscribeContextEvents) {
      this.unsubscribeContextEvents();
      this.unsubscribeContextEvents = null;
    }
  }

  private handleApiBefore(ev: ApiCallEvent): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    if (ev.target !== undefined && !this.host.ownsTarget(ev.target)) return;

    const { cls, method } = splitApiName(ev.name);
    const parentId = chunk.groupStack.length > 0 ? chunk.groupStack[chunk.groupStack.length - 1] : undefined;
    const stack = parseStackFrames(ev.stack);
    if (this.captureSources) {
      for (const f of stack) chunk.sourceFiles.add(f.file);
    }
    const pageId = this.host.pageIdForTarget(ev.target) ?? this.defaultPageId();
    const params = buildActionParams(ev);
    const page = this.pickPage(pageId);
    const pageUrl = page ? redactUrl(page.url()) : '';
    const locatorDesc = ev.locator ? redactSecrets(ev.locator) : undefined;
    const selectorStr =
      typeof params.selector === 'string' && params.selector
        ? redactSecrets(params.selector)
        : locatorDesc;

    let probe: Promise<ActionProbeResult> | undefined;
    const locatorTarget = CAPTURE_METHODS.has(ev.name) ? asLocatorTarget(ev.target) : null;
    if (locatorTarget && (this.captureScreenshots || this.captureSnapshots)) {
      probe = this.probeLocatorMetadata(locatorTarget);
      const trackedProbe = probe.then(() => undefined, () => undefined);
      this.pendingCaptures.add(trackedProbe);
      void trackedProbe.finally(() => {
        this.pendingCaptures.delete(trackedProbe);
      });
    }

    this.activeCallIds.set(ev.callId, { pageId, apiName: ev.name, probe });
    chunk.traceEvents.push({
      type: 'before',
      callId: ev.callId,
      ...(parentId ? { parentId } : {}),
      startTime: ev.startTime,
      class: cls,
      method,
      apiName: ev.name,
      params,
      ...(locatorDesc ? { locator: locatorDesc } : {}),
      ...(selectorStr ? { selector: selectorStr } : {}),
      ...(pageUrl ? { pageUrl } : {}),
      ...(pageId ? { pageId } : {}),
      ...(stack.length > 0 ? { stack } : {}),
    });
  }

  private handleApiAfter(ev: ApiCallEvent, endTime: number, error?: unknown): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    const tracked = this.activeCallIds.get(ev.callId);
    if (!tracked) return;
    this.activeCallIds.delete(ev.callId);

    const page = this.pickPage(tracked.pageId);
    const pageUrl = page ? redactUrl(page.url()) : '';
    const afterEvent: Record<string, unknown> = {
      type: 'after',
      callId: ev.callId,
      endTime,
      ...(pageUrl ? { pageUrl } : {}),
    };
    if (error !== undefined) {
      afterEvent.error = serializeError(error);
    }
    chunk.traceEvents.push(afterEvent);

    if (tracked.probe) {
      const attachTask = tracked.probe
        .then((meta) => {
          if (meta.box) afterEvent.box = meta.box;
          if (meta.domSnippet) afterEvent.domSnippet = meta.domSnippet;
          if (meta.ariaSnapshot) afterEvent.ariaSnapshot = meta.ariaSnapshot;
        })
        .catch(() => undefined);
      this.pendingCaptures.add(attachTask);
      void attachTask.finally(() => {
        this.pendingCaptures.delete(attachTask);
      });
    }

    const shouldCapture =
      (this.captureScreenshots || this.captureSnapshots) &&
      (CAPTURE_METHODS.has(ev.name) || error !== undefined);
    if (shouldCapture) {
      const now = performance.now();
      if (error !== undefined || now - chunk.lastCaptureAt >= CAPTURE_THROTTLE_MS) {
        chunk.lastCaptureAt = now;
        this.scheduleCapture(chunk, ev.callId, tracked.pageId, tracked.probe);
      }
    }
  }

  private async probeLocatorMetadata(target: LocatorTargetLike): Promise<ActionProbeResult> {
    const withTimeout = <T>(p: Promise<T>): Promise<T | null> =>
      Promise.race([
        p.catch(() => null),
        new Promise<null>((resolve) => {
          const t = setTimeout(() => resolve(null), LOCATOR_PROBE_TIMEOUT_MS);
          (t as { unref?: () => void }).unref?.();
        }),
      ]);

    const boxPromise = withTimeout(
      target.client
        .send(target.sessionId, 'locator_query', {
          locator: target.chain,
          query: { query: 'bounding_box' },
          timeout_ms: 0,
        })
        .then((resp) => normalizeBoundingBox(resp.data?.payload))
    );

    const domPromise = this.captureSnapshots
      ? withTimeout(
          target.client
            .send(target.sessionId, 'locator_query', {
              locator: target.chain,
              query: {
                query: 'evaluate',
                expression:
                  '(el) => (el && typeof el.outerHTML === "string" ? el.outerHTML.slice(0, 1024) : "")',
                arg: null,
              },
              timeout_ms: 0,
            })
            .then((resp) => {
              const payload = resp.data?.payload as { __pr_val?: unknown } | undefined;
              return typeof payload?.__pr_val === 'string' && payload.__pr_val
                ? truncateRedacted(payload.__pr_val, MAX_DOM_SNIPPET_CHARS)
                : undefined;
            })
        )
      : Promise.resolve(null);

    const ariaPromise = this.captureSnapshots
      ? withTimeout(
          target.client
            .send(target.sessionId, 'locator_query', {
              locator: target.chain,
              query: { query: 'aria_snapshot' },
              timeout_ms: 0,
            })
            .then((resp) =>
              typeof resp.data?.payload === 'string' && resp.data.payload
                ? truncateRedacted(resp.data.payload, MAX_ARIA_SNAPSHOT_CHARS)
                : undefined
            )
        )
      : Promise.resolve(null);

    const [box, domSnippet, ariaSnapshot] = await Promise.all([
      boxPromise,
      domPromise,
      ariaPromise,
    ]);
    const result: ActionProbeResult = {};
    if (box) result.box = box;
    if (domSnippet) result.domSnippet = domSnippet;
    if (ariaSnapshot) result.ariaSnapshot = ariaSnapshot;
    return result;
  }

  private defaultPageId(): string {
    const pages = this.host.pagesForTrace();
    return pages.length > 0 ? `page@${pages[0].sessionId}` : 'page@1';
  }

  private pickPage(pageId?: string): TracingPageHandle | null {
    const pages = this.host.pagesForTrace().filter((p) => !p.isClosed());
    if (pages.length === 0) return null;
    if (pageId) {
      const matched = pages.find((p) => `page@${p.sessionId}` === pageId);
      if (matched) return matched;
    }
    return pages[0];
  }

  private scheduleCapture(
    chunk: TraceChunkState,
    callId: string,
    pageId: string,
    probe?: Promise<ActionProbeResult>
  ): void {
    const task = this.captureStateForChunk(chunk, callId, pageId, probe).catch(() => undefined);
    this.pendingCaptures.add(task);
    void task.finally(() => {
      this.pendingCaptures.delete(task);
    });
  }

  private async captureStateForChunk(
    chunk: TraceChunkState,
    callId: string,
    pageId: string,
    probe?: Promise<ActionProbeResult>
  ): Promise<void> {
    if (this.chunk !== chunk) return;
    const page = this.pickPage(pageId);
    if (!page || page.isClosed()) return;
    const resolvedPageId = `page@${page.sessionId}`;
    const viewport = page.viewportSize() ?? { width: 1280, height: 720 };
    const probeMeta = probe ? await probe.catch(() => ({} as ActionProbeResult)) : undefined;

    if (this.captureScreenshots && chunk.screenshotCount < MAX_TRACE_SCREENSHOTS) {
      const imgBuf = await page.captureTraceScreenshot().catch(() => null);
      if (imgBuf && imgBuf.length > 0 && this.chunk === chunk) {
        const ext = detectImageExt(imgBuf);
        const sha1 = `${sha1Hex(imgBuf)}.${ext}`;
        if (addChunkResource(chunk, `resources/${sha1}`, imgBuf)) {
          chunk.screenshotCount++;
          chunk.traceEvents.push({
            type: 'screencast-frame',
            pageId: resolvedPageId,
            callId,
            sha1,
            width: viewport.width,
            height: viewport.height,
            timestamp: performance.now(),
            frameSwapWallTime: Date.now(),
            ...(probeMeta?.box ? { box: probeMeta.box } : {}),
          });
        }
      }
    }

    if (this.captureSnapshots && chunk.snapshotCount < MAX_TRACE_SNAPSHOTS) {
      const html = await page.captureTraceHtml().catch(() => null);
      if (typeof html === 'string' && this.chunk === chunk) {
        const trimmed =
          html.length > MAX_SNAPSHOT_HTML_BYTES ? html.slice(0, MAX_SNAPSHOT_HTML_BYTES) : html;
        const safeHtml = redactSecrets(trimmed);
        const domSnippet =
          safeHtml.length > MAX_SNAPSHOT_DOM_PREVIEW_CHARS
            ? `${safeHtml.slice(0, MAX_SNAPSHOT_DOM_PREVIEW_CHARS)}…`
            : safeHtml;
        chunk.snapshotCount++;
        chunk.traceEvents.push({
          type: 'frame-snapshot',
          snapshot: {
            callId,
            snapshotName: `after@${callId}`,
            pageId: resolvedPageId,
            frameId: `frame@${page.sessionId}`,
            frameUrl: redactUrl(page.url()),
            doctype: 'html',
            html: htmlToSnapshotTuple(safeHtml),
            viewport,
            timestamp: performance.now(),
            resourceOverrides: [],
            ...(domSnippet ? { domSnippet } : {}),
            ...(probeMeta?.ariaSnapshot ? { ariaSnapshot: probeMeta.ariaSnapshot } : {}),
          },
        });
      }
    }
  }

  private recordConsole(msg: ConsoleMessage): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    const loc = msg.location();
    chunk.traceEvents.push({
      type: 'console',
      time: performance.now(),
      messageType: msg.type(),
      text: redactSecrets(msg.text()),
      location: {
        url: redactUrl(loc?.url ?? ''),
        lineNumber: loc?.lineNumber ?? 0,
        columnNumber: loc?.columnNumber ?? 0,
      },
      pageId: this.defaultPageId(),
    });
  }

  private recordPageError(err: Error): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    chunk.traceEvents.push({
      type: 'event',
      time: performance.now(),
      class: 'Page',
      method: 'pageError',
      params: {
        error: {
          error: serializeError(err),
        },
      },
      pageId: this.defaultPageId(),
    });
  }

  private recordResponse(res: Response): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    const req = res.request();
    const reqHeaders = headersRecordToArray(req.headers());
    const resHeaders = headersRecordToArray(res.headers());
    const mimeType =
      resHeaders.find((h) => h.name.toLowerCase() === 'content-type')?.value?.split(';')[0]?.trim() ||
      'application/octet-stream';
    const contentLengthHeader = resHeaders.find((h) => h.name.toLowerCase() === 'content-length')?.value;
    const size = contentLengthHeader ? Number.parseInt(contentLengthHeader, 10) || 0 : 0;

    chunk.networkEvents.push({
      type: 'resource-snapshot',
      snapshot: {
        pageref: this.defaultPageId(),
        startedDateTime: new Date().toISOString(),
        time: 0,
        request: {
          method: req.method(),
          url: redactUrl(req.url()),
          httpVersion: 'HTTP/1.1',
          cookies: [],
          headers: reqHeaders,
          queryString: parseQueryParams(req.url()),
          headersSize: -1,
          bodySize: req.postData() ? Buffer.byteLength(req.postData()!, 'utf8') : 0,
        },
        response: {
          status: res.status(),
          statusText: res.statusText(),
          httpVersion: 'HTTP/1.1',
          cookies: [],
          headers: resHeaders,
          content: {
            size,
            mimeType,
          },
          redirectURL: redactUrl(
            resHeaders.find((h) => h.name.toLowerCase() === 'location')?.value ?? ''
          ),
          headersSize: -1,
          bodySize: size,
        },
        cache: {},
        timings: { send: 0, wait: 0, receive: 0 },
        _monotonicTime: performance.now(),
      },
    });
  }

  private recordRequestFailed(req: Request): void {
    const chunk = this.chunk;
    if (!this.started || !chunk) return;
    const reqHeaders = headersRecordToArray(req.headers());
    const failureText = req.failure()?.errorText ?? 'net::ERR_FAILED';
    chunk.networkEvents.push({
      type: 'resource-snapshot',
      snapshot: {
        pageref: this.defaultPageId(),
        startedDateTime: new Date().toISOString(),
        time: 0,
        request: {
          method: req.method(),
          url: redactUrl(req.url()),
          httpVersion: 'HTTP/1.1',
          cookies: [],
          headers: reqHeaders,
          queryString: parseQueryParams(req.url()),
          headersSize: -1,
          bodySize: req.postData() ? Buffer.byteLength(req.postData()!, 'utf8') : 0,
        },
        response: {
          status: -1,
          statusText: '',
          httpVersion: 'HTTP/1.1',
          cookies: [],
          headers: [],
          content: {
            size: -1,
            mimeType: 'x-unknown',
          },
          redirectURL: '',
          headersSize: -1,
          bodySize: -1,
          _failureText: failureText,
        },
        cache: {},
        timings: { send: 0, wait: 0, receive: 0 },
        _monotonicTime: performance.now(),
      },
    });
  }

  private async flushAndWriteChunk(chunk: TraceChunkState, targetPath: string): Promise<void> {
    // Flush pending telemetry (console + network) from all open pages.
    for (const p of this.host.pagesForTrace()) {
      if (!p.isClosed()) {
        await p.flushTelemetryForTrace().catch(() => undefined);
      }
    }

    // Wait for any in-flight screenshot/snapshot captures (bounded).
    if (this.pendingCaptures.size > 0) {
      await Promise.race([
        Promise.allSettled([...this.pendingCaptures]),
        new Promise<void>((r) => setTimeout(r, CAPTURE_FLUSH_TIMEOUT_MS)),
      ]);
    }

    // Ensure at least one screenshot / snapshot if enabled and none captured yet.
    const needsFallbackScreenshot = this.captureScreenshots && chunk.screenshotCount === 0;
    const needsFallbackSnapshot = this.captureSnapshots && chunk.snapshotCount === 0;
    if (needsFallbackScreenshot || needsFallbackSnapshot) {
      await Promise.race([
        this.captureStateForChunk(chunk, 'final@0', this.defaultPageId()).catch(() => undefined),
        new Promise<void>((r) => setTimeout(r, CAPTURE_FLUSH_TIMEOUT_MS)),
      ]);
    }

    // Close any unclosed tracing groups cleanly.
    while (chunk.groupStack.length > 0) {
      const callId = chunk.groupStack.pop()!;
      chunk.traceEvents.push({
        type: 'after',
        callId,
        endTime: performance.now(),
      });
    }

    // Bundle source files if `sources: true`.
    if (this.captureSources && chunk.sourceFiles.size > 0) {
      for (const filePath of chunk.sourceFiles) {
        try {
          const stat = await fs.stat(filePath);
          if (!stat.isFile() || stat.size > MAX_SOURCE_FILE_BYTES) continue;
          const content = await fs.readFile(filePath);
          const key = `resources/src@${sha1Hex(filePath)}.txt`;
          addChunkResource(chunk, key, content);
        } catch {
          // Ignore unreadable or virtual source paths
        }
      }
    }

    const traceNdjson = chunk.traceEvents.map((ev) => JSON.stringify(ev)).join('\n') + '\n';
    const networkNdjson =
      chunk.networkEvents.length > 0
        ? chunk.networkEvents.map((ev) => JSON.stringify(ev)).join('\n') + '\n'
        : '';

    const files: Array<{ name: string; data: Buffer }> = [
      { name: 'trace.trace', data: Buffer.from(traceNdjson, 'utf8') },
      { name: 'trace.network', data: Buffer.from(networkNdjson, 'utf8') },
    ];
    for (const [resName, data] of chunk.resources.entries()) {
      files.push({ name: resName, data });
    }

    const zipBuf = createZipArchive(files);
    await atomicWriteFile(targetPath, zipBuf);
  }
}
