import { createHash, randomUUID } from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import path from 'node:path';
import {
  redactBodyTextCanonical,
  redactHeadersMap,
  redactSecrets,
  redactUrl,
} from './audits/redact.ts';
import type { BrowserContext, MockMode, MockOptions, Request, Route } from './types.ts';
import { isTextMimeType } from './utils.ts';

export interface MockVaultRequestRecord {
  method: string;
  url: string;
  canonicalUrl: string;
  headers: Record<string, string>;
  bodyHash?: string;
  bodyPreview?: string;
}

export interface MockVaultResponseRecord {
  status: number;
  headers: Record<string, string>;
  body: string;
  bodyEncoding: 'utf8' | 'base64';
}

export interface MockVaultEntry {
  key: string;
  request: MockVaultRequestRecord;
  response: MockVaultResponseRecord;
}

export interface MockVaultFile {
  version: 1;
  testId: string;
  recordedAt: string;
  entries: MockVaultEntry[];
}

export interface ResolvedMockConfig {
  mode: Exclude<MockMode, 'off'>;
  dir: string;
  url?: string | RegExp;
  filter: 'api' | 'all';
  strict: boolean;
  ignoreQueryParams: string[];
  ignoreBodyFields: string[];
}

const DEFAULT_VOLATILE_QUERY_PARAMS = new Set([
  '_',
  't',
  'ts',
  'timestamp',
  'nonce',
  'state',
  'cb',
  'cachebust',
  'cache_bust',
  'requestid',
  'request_id',
  'correlationid',
  'correlation_id',
  'traceid',
  'trace_id',
  'x-request-id',
]);

const DEFAULT_VOLATILE_BODY_FIELDS = new Set([
  'timestamp',
  'createdat',
  'updatedat',
  'created_at',
  'updated_at',
  'nonce',
  'requestid',
  'request_id',
  'correlationid',
  'correlation_id',
  'idempotencykey',
  'idempotency_key',
  'clienttimestamp',
  'client_timestamp',
]);

const UUID_RE = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
const ISO_TS_RE = /\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})\b/g;
const EPOCH_MS_RE = /\b1[5-9]\d{11}\b/g;

const STRIP_RESPONSE_HEADERS = new Set([
  'content-encoding',
  'content-length',
  'transfer-encoding',
  'connection',
]);

export function resolveMockConfig(
  useMock: MockMode | MockOptions | undefined,
  envMode: string | undefined,
  envDir: string | undefined
): ResolvedMockConfig | undefined {
  const base: Partial<MockOptions> =
    typeof useMock === 'string'
      ? { mode: useMock }
      : useMock && typeof useMock === 'object'
        ? { ...useMock }
        : {};

  const rawMode = (envMode?.trim() || base.mode || '').toLowerCase();
  if (!rawMode || rawMode === 'off') {
    return undefined;
  }
  if (rawMode !== 'record' && rawMode !== 'replay' && rawMode !== 'auto') {
    throw new Error(
      `Invalid mock mode "${rawMode}". Expected one of: record, replay, auto, off`
    );
  }

  const dir = (envDir?.trim() || base.dir?.trim() || '.playright/mocks').trim();
  return {
    mode: rawMode,
    dir,
    url: base.url,
    filter: base.filter === 'all' ? 'all' : 'api',
    strict: base.strict ?? true,
    ignoreQueryParams: Array.isArray(base.ignoreQueryParams) ? base.ignoreQueryParams : [],
    ignoreBodyFields: Array.isArray(base.ignoreBodyFields) ? base.ignoreBodyFields : [],
  };
}

export function normalizeVolatileString(value: string): string {
  return value
    .replace(UUID_RE, '<uuid>')
    .replace(ISO_TS_RE, '<timestamp>')
    .replace(EPOCH_MS_RE, '<epoch>');
}

export function canonicalizeUrl(
  rawUrl: string,
  extraIgnoreParams: string[] = []
): string {
  const ignore = new Set(DEFAULT_VOLATILE_QUERY_PARAMS);
  for (const p of extraIgnoreParams) {
    ignore.add(p.toLowerCase());
  }

  // Redact sensitive credentials/query params BEFORE canonicalizing so `canonicalUrl` and `key`
  // never leak secrets into `.mock.json` while remaining deterministic across record & replay.
  const safeUrl = redactUrl(rawUrl);

  let parsed: URL;
  try {
    parsed = new URL(safeUrl);
  } catch {
    return redactInlineSecrets(normalizeVolatileString(safeUrl));
  }

  // Normalize ephemeral localhost / 127.0.0.1 dev-server ports so CI & local match.
  const host =
    parsed.hostname === 'localhost' ||
    parsed.hostname === '127.0.0.1' ||
    parsed.hostname === '[::1]'
      ? 'localhost'
      : parsed.host.toLowerCase();

  const pathname = redactInlineSecrets(normalizeVolatileString(parsed.pathname));

  const keptParams: Array<[string, string]> = [];
  for (const [k, v] of parsed.searchParams.entries()) {
    if (ignore.has(k.toLowerCase())) continue;
    keptParams.push([k, redactInlineSecrets(normalizeVolatileString(v))]);
  }
  keptParams.sort((a, b) => (a[0] === b[0] ? a[1].localeCompare(b[1]) : a[0].localeCompare(b[0])));

  const qs =
    keptParams.length > 0
      ? `?${keptParams.map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`).join('&')}`
      : '';

  return `${host}${pathname}${qs}`;
}

function canonicalizeJsonValue(val: unknown, ignoreFields: Set<string>): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === 'string') return normalizeVolatileString(val);
  if (typeof val !== 'object') return val;
  if (Array.isArray(val)) {
    return val.map((item) => canonicalizeJsonValue(item, ignoreFields));
  }
  const obj = val as Record<string, unknown>;
  const sorted: Record<string, unknown> = {};
  for (const key of Object.keys(obj).sort()) {
    if (ignoreFields.has(key.toLowerCase())) {
      sorted[key] = '<volatile>';
    } else {
      sorted[key] = canonicalizeJsonValue(obj[key], ignoreFields);
    }
  }
  return sorted;
}

export function canonicalizeBody(
  rawBody: string | null | undefined,
  extraIgnoreFields: string[] = []
): { hash: string; canonicalText: string } | undefined {
  if (!rawBody) return undefined;
  const ignore = new Set(DEFAULT_VOLATILE_BODY_FIELDS);
  for (const f of extraIgnoreFields) {
    ignore.add(f.toLowerCase());
  }

  let canonicalText: string;
  try {
    const parsed = JSON.parse(rawBody);
    canonicalText = JSON.stringify(canonicalizeJsonValue(parsed, ignore));
  } catch {
    canonicalText = normalizeVolatileString(rawBody);
  }
  const hash = createHash('sha256').update(canonicalText).digest('hex').slice(0, 16);
  return { hash, canonicalText };
}

export function buildMockKey(
  method: string,
  rawUrl: string,
  rawBody: string | null | undefined,
  options?: { ignoreQueryParams?: string[]; ignoreBodyFields?: string[] }
): { key: string; canonicalUrl: string; bodyHash?: string } {
  const m = method.toUpperCase();
  const canonicalUrl = canonicalizeUrl(rawUrl, options?.ignoreQueryParams);
  const body = canonicalizeBody(rawBody, options?.ignoreBodyFields);
  const key = body ? `${m} ${canonicalUrl}#${body.hash}` : `${m} ${canonicalUrl}`;
  return { key, canonicalUrl, bodyHash: body?.hash };
}

export function redactHeaders(headers: Record<string, string>): Record<string, string> {
  return redactHeadersMap(headers, '<redacted>');
}

export function redactInlineSecrets(text: string): string {
  return redactSecrets(text, '<redacted>');
}

export function redactBodyText(text: string, contentType?: string): string {
  return redactBodyTextCanonical(text, contentType, '<redacted>');
}

export function vaultFileNameForTest(testId: string): string {
  const hash = createHash('sha256').update(testId).digest('hex').slice(0, 8);
  const slug = testId
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 64) || 'test';
  return `${slug}-${hash}.mock.json`;
}

export class MockVaultSession {
  readonly vaultPath: string;
  readonly effectiveMode: 'record' | 'replay';
  private readonly testId: string;
  private readonly config: ResolvedMockConfig;
  private readonly recordedEntries: MockVaultEntry[] = [];
  private readonly replayIndex = new Map<string, MockVaultEntry[]>();
  private readonly replayCursor = new Map<string, number>();
  private flushed = false;
  readonly misses: string[] = [];

  private constructor(
    vaultPath: string,
    effectiveMode: 'record' | 'replay',
    testId: string,
    config: ResolvedMockConfig,
    loaded?: MockVaultFile
  ) {
    this.vaultPath = vaultPath;
    this.effectiveMode = effectiveMode;
    this.testId = testId;
    this.config = config;
    if (loaded) {
      for (const entry of loaded.entries) {
        const list = this.replayIndex.get(entry.key) ?? [];
        list.push(entry);
        this.replayIndex.set(entry.key, list);
      }
    }
  }

  static async attach(
    context: BrowserContext,
    testId: string,
    cwd: string,
    config: ResolvedMockConfig
  ): Promise<MockVaultSession> {
    const dir = path.isAbsolute(config.dir) ? config.dir : path.resolve(cwd, config.dir);
    const vaultPath = path.join(dir, vaultFileNameForTest(testId));

    let effectiveMode: 'record' | 'replay';
    let loaded: MockVaultFile | undefined;

    const loadVaultFile = async (): Promise<MockVaultFile> => {
      const st = await fs.lstat(vaultPath);
      if (st.isSymbolicLink() || !st.isFile()) {
        throw new Error(`Refusing to load non-regular or symlinked mock vault at ${vaultPath}`);
      }
      const raw = await fs.readFile(vaultPath, 'utf8');
      try {
        return JSON.parse(raw) as MockVaultFile;
      } catch (err) {
        throw new Error(
          `Failed to parse PlayRight Mock Vault at ${vaultPath}: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    };

    if (config.mode === 'record') {
      effectiveMode = 'record';
    } else if (config.mode === 'replay') {
      effectiveMode = 'replay';
      if (fsSync.existsSync(vaultPath)) {
        loaded = await loadVaultFile();
      } else if (config.strict) {
        throw new Error(
          `PlayRight Mock Vault not found for "${testId}" at ${vaultPath}. Record it first with --mock=record or --mock=auto.`
        );
      }
    } else {
      // 'auto': replay if vault exists, otherwise record.
      if (fsSync.existsSync(vaultPath)) {
        effectiveMode = 'replay';
        loaded = await loadVaultFile();
      } else {
        effectiveMode = 'record';
      }
    }

    const session = new MockVaultSession(vaultPath, effectiveMode, testId, config, loaded);
    const pattern = config.url ?? '**/*';
    await context.route(pattern, (route, request) => session.handleRoute(route, request));
    return session;
  }

  private shouldIntercept(request: Request): boolean {
    if (this.config.filter === 'all') return true;
    const rt = request.resourceType();
    return rt === 'fetch' || rt === 'xhr';
  }

  private async handleRoute(route: Route, request: Request): Promise<void> {
    if (!this.shouldIntercept(request)) {
      await route.continue();
      return;
    }

    const method = request.method();
    const rawUrl = request.url();
    const rawBody = request.postData();
    const { key, canonicalUrl, bodyHash } = buildMockKey(method, rawUrl, rawBody, {
      ignoreQueryParams: this.config.ignoreQueryParams,
      ignoreBodyFields: this.config.ignoreBodyFields,
    });

    if (this.effectiveMode === 'replay') {
      const bucket = this.replayIndex.get(key);
      if (bucket && bucket.length > 0) {
        const cursor = this.replayCursor.get(key) ?? 0;
        const entry = bucket[Math.min(cursor, bucket.length - 1)];
        this.replayCursor.set(key, cursor + 1);
        const bodyBuf =
          entry.response.bodyEncoding === 'base64'
            ? Buffer.from(entry.response.body, 'base64')
            : Buffer.from(entry.response.body, 'utf8');
        const replayHeaders: Record<string, string> = {};
        for (const [hk, hv] of Object.entries(entry.response.headers)) {
          if (hv === '<redacted>') continue;
          if (!STRIP_RESPONSE_HEADERS.has(hk.toLowerCase())) {
            replayHeaders[hk] = hv;
          }
        }
        await route.fulfill({
          status: entry.response.status,
          headers: replayHeaders,
          body: bodyBuf,
        });
        return;
      }

      this.misses.push(key);
      if (this.config.strict) {
        await route.fulfill({
          status: 502,
          contentType: 'application/json',
          body: JSON.stringify({
            error: 'PlayRight Mock Vault miss',
            key,
            vault: this.vaultPath,
          }),
        });
      } else {
        await route.continue();
      }
      return;
    }

    // Record mode: fetch live, store redacted entry, fulfill browser with live response.
    let liveStatus: number;
    let liveHeaders: Record<string, string>;
    let liveBodyBuf: Buffer;
    try {
      const apiResponse = await route.fetch();
      liveStatus = apiResponse.status();
      liveHeaders = apiResponse.headers();
      liveBodyBuf = await apiResponse.body();
    } catch {
      await route.abort().catch(() => {});
      return;
    }
    const contentType = liveHeaders['content-type'] || liveHeaders['Content-Type'] || '';

    let storedBody: string;
    let bodyEncoding: 'utf8' | 'base64';
    if (isTextMimeType(contentType)) {
      storedBody = redactBodyText(liveBodyBuf.toString('utf8'), contentType);
      bodyEncoding = 'utf8';
    } else {
      storedBody = liveBodyBuf.toString('base64');
      bodyEncoding = 'base64';
    }

    const reqHeaders = await request.allHeaders().catch(() => request.headers());
    const redactedPreview = rawBody
      ? redactBodyText(rawBody, reqHeaders['content-type']).slice(0, 2048)
      : undefined;

    this.recordedEntries.push({
      key,
      request: {
        method: method.toUpperCase(),
        url: redactUrl(rawUrl),
        canonicalUrl,
        headers: redactHeaders(reqHeaders),
        ...(bodyHash ? { bodyHash } : {}),
        ...(redactedPreview ? { bodyPreview: redactedPreview } : {}),
      },
      response: {
        status: liveStatus,
        headers: redactHeaders(liveHeaders),
        body: storedBody,
        bodyEncoding,
      },
    });

    const fulfillHeaders: Record<string, string> = {};
    for (const [hk, hv] of Object.entries(liveHeaders)) {
      if (!STRIP_RESPONSE_HEADERS.has(hk.toLowerCase())) {
        fulfillHeaders[hk] = hv;
      }
    }
    await route.fulfill({
      status: liveStatus,
      headers: fulfillHeaders,
      body: liveBodyBuf,
    });
  }

  async flush(): Promise<void> {
    if (this.flushed || this.effectiveMode !== 'record') return;
    this.flushed = true;
    const dir = path.dirname(this.vaultPath);
    await fs.mkdir(dir, { recursive: true });
    const payload: MockVaultFile = {
      version: 1,
      testId: this.testId,
      recordedAt: new Date().toISOString(),
      entries: this.recordedEntries,
    };
    const json = JSON.stringify(payload, null, 2);
    const tmp = `${this.vaultPath}.tmp.${process.pid}.${randomUUID()}`;
    try {
      await fs.writeFile(tmp, json, { encoding: 'utf8', mode: 0o600, flag: 'wx' });
      await fs.chmod(tmp, 0o600).catch(() => {});
      await fs.rename(tmp, this.vaultPath);
    } catch (err) {
      await fs.unlink(tmp).catch(() => {});
      throw err;
    }
  }
}
