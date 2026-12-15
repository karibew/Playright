import { createHash, randomUUID } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import zlib from 'node:zlib';
import type {
  RecordHarOptions,
  Request,
  Response,
  Route,
  RouteFromHAROptions,
} from './types.ts';

// ---------------------------------------------------------------------------
// HAR 1.2 data model
// ---------------------------------------------------------------------------

export interface HarHeader {
  name: string;
  value: string;
}

export interface HarQueryParam {
  name: string;
  value: string;
}

export interface HarCookie {
  name: string;
  value: string;
}

export interface HarPostData {
  mimeType: string;
  text: string;
  params?: Array<{ name: string; value?: string; fileName?: string; contentType?: string }>;
}

export interface HarRequest {
  method: string;
  url: string;
  httpVersion: string;
  cookies: HarCookie[];
  headers: HarHeader[];
  queryString: HarQueryParam[];
  postData?: HarPostData;
  headersSize: number;
  bodySize: number;
}

export interface HarContent {
  size: number;
  compression?: number;
  mimeType: string;
  text?: string;
  encoding?: string;
  _file?: string;
}

export interface HarResponse {
  status: number;
  statusText: string;
  httpVersion: string;
  cookies: HarCookie[];
  headers: HarHeader[];
  content: HarContent;
  redirectURL: string;
  headersSize: number;
  bodySize: number;
  _transferSize?: number;
  _failureText?: string;
}

export interface HarEntry {
  startedDateTime: string;
  time: number;
  request: HarRequest;
  response: HarResponse;
  cache: Record<string, unknown>;
  timings: { send: number; wait: number; receive: number; [key: string]: number };
}

export interface HarLog {
  version: string;
  creator: { name: string; version: string };
  browser?: { name: string; version: string };
  pages?: Array<{
    startedDateTime: string;
    id: string;
    title: string;
    pageTimings: { onContentLoad: number; onLoad: number };
  }>;
  entries: HarEntry[];
}

export interface HarFile {
  log: HarLog;
}

// ---------------------------------------------------------------------------
// Minimal pure-Node ZIP reader & writer (STORE + DEFLATE, CRC32, zip-slip guard)
// ---------------------------------------------------------------------------

const CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[i] = c >>> 0;
  }
  return table;
})();

export function crc32(data: Uint8Array): number {
  let c = 0xffffffff;
  for (let i = 0; i < data.length; i++) {
    c = CRC32_TABLE[(c ^ data[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

/**
 * Validates a relative archive entry name against zip-slip path traversal.
 * Rejects absolute paths, drive letters, NUL bytes, and `..` segments.
 */
export function validateZipEntryName(rawName: string): string {
  if (!rawName || rawName.includes('\0')) {
    throw new Error(`Invalid ZIP entry path: ${JSON.stringify(rawName)}`);
  }
  const normalized = rawName.replace(/\\/g, '/');
  if (normalized.startsWith('/') || /^[A-Za-z]:/.test(normalized)) {
    throw new Error(`Invalid ZIP entry path (absolute): ${rawName}`);
  }
  const segments = normalized.split('/');
  const clean: string[] = [];
  for (const seg of segments) {
    if (seg === '..') {
      throw new Error(`Invalid ZIP entry path (traversal): ${rawName}`);
    }
    if (seg === '' || seg === '.') continue;
    clean.push(seg);
  }
  if (clean.length === 0) {
    throw new Error(`Invalid ZIP entry path (empty): ${rawName}`);
  }
  return clean.join('/');
}

function dosDateTime(date: Date): { time: number; dosDate: number } {
  const year = Math.max(1980, date.getFullYear());
  const dosDate = ((year - 1980) << 9) | ((date.getMonth() + 1) << 5) | date.getDate();
  const time = (date.getHours() << 11) | (date.getMinutes() << 5) | (date.getSeconds() >> 1);
  return { time, dosDate };
}

export function createZipArchive(files: Array<{ name: string; data: Buffer }>): Buffer {
  const localParts: Buffer[] = [];
  const centralParts: Buffer[] = [];
  let offset = 0;
  const { time, dosDate } = dosDateTime(new Date());

  for (const file of files) {
    const safeName = validateZipEntryName(file.name);
    const nameBuf = Buffer.from(safeName, 'utf8');
    const raw = file.data;
    const checksum = crc32(raw);

    let method = 0;
    let payload: Buffer = raw;
    if (raw.length > 0) {
      const deflated = zlib.deflateRawSync(raw);
      if (deflated.length < raw.length) {
        method = 8;
        payload = deflated;
      }
    }

    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0); // local file header signature
    lfh.writeUInt16LE(20, 4); // version needed to extract (2.0)
    lfh.writeUInt16LE(0x0800, 6); // general purpose bit flag: UTF-8
    lfh.writeUInt16LE(method, 8);
    lfh.writeUInt16LE(time, 10);
    lfh.writeUInt16LE(dosDate, 12);
    lfh.writeUInt32LE(checksum, 14);
    lfh.writeUInt32LE(payload.length, 18);
    lfh.writeUInt32LE(raw.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28); // extra field length

    localParts.push(lfh, nameBuf, payload);

    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0); // central directory header signature
    cdh.writeUInt16LE(20, 4); // version made by
    cdh.writeUInt16LE(20, 6); // version needed
    cdh.writeUInt16LE(0x0800, 8); // UTF-8 flag
    cdh.writeUInt16LE(method, 10);
    cdh.writeUInt16LE(time, 12);
    cdh.writeUInt16LE(dosDate, 14);
    cdh.writeUInt32LE(checksum, 16);
    cdh.writeUInt32LE(payload.length, 20);
    cdh.writeUInt32LE(raw.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30); // extra length
    cdh.writeUInt16LE(0, 32); // comment length
    cdh.writeUInt16LE(0, 34); // disk number start
    cdh.writeUInt16LE(0, 36); // internal file attributes
    cdh.writeUInt32LE(0, 38); // external file attributes
    cdh.writeUInt32LE(offset, 42); // relative offset of local header

    centralParts.push(cdh, nameBuf);
    offset += lfh.length + nameBuf.length + payload.length;
  }

  const centralDir = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0); // end of central dir signature
  eocd.writeUInt16LE(0, 4); // number of this disk
  eocd.writeUInt16LE(0, 6); // disk where central dir starts
  eocd.writeUInt16LE(files.length, 8); // entries on this disk
  eocd.writeUInt16LE(files.length, 10); // total entries
  eocd.writeUInt32LE(centralDir.length, 12); // size of central dir
  eocd.writeUInt32LE(offset, 16); // offset of start of central dir
  eocd.writeUInt16LE(0, 20); // comment length

  return Buffer.concat([...localParts, centralDir, eocd]);
}

const MAX_ZIP_ENTRY_BYTES = 64 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES = 256 * 1024 * 1024;

export function readZipArchive(buf: Buffer): Map<string, Buffer> {
  if (buf.length < 22) {
    throw new Error('Invalid ZIP archive: file too short');
  }
  // Scan backwards for End of Central Directory signature (0x06054b50)
  const minPos = Math.max(0, buf.length - 65557);
  let eocdOffset = -1;
  for (let pos = buf.length - 22; pos >= minPos; pos--) {
    if (buf.readUInt32LE(pos) === 0x06054b50) {
      const commentLen = buf.readUInt16LE(pos + 20);
      if (pos + 22 + commentLen === buf.length) {
        eocdOffset = pos;
        break;
      }
    }
  }
  if (eocdOffset < 0) {
    throw new Error('Invalid ZIP archive: End of Central Directory not found');
  }

  const totalEntries = buf.readUInt16LE(eocdOffset + 10);
  const cdSize = buf.readUInt32LE(eocdOffset + 12);
  const cdOffset = buf.readUInt32LE(eocdOffset + 16);
  if (totalEntries === 0xffff || cdSize === 0xffffffff || cdOffset === 0xffffffff) {
    throw new Error('Unsupported ZIP64 archive');
  }
  const cdEnd = cdOffset + cdSize;
  if (cdEnd > buf.length) {
    throw new Error('Invalid ZIP archive: Central Directory out of bounds');
  }

  const result = new Map<string, Buffer>();
  let totalDecompressed = 0;
  let pos = cdOffset;
  for (let i = 0; i < totalEntries; i++) {
    if (pos + 46 > cdEnd || buf.readUInt32LE(pos) !== 0x02014b50) {
      throw new Error(`Invalid ZIP archive: bad Central Directory header at offset ${pos}`);
    }
    const method = buf.readUInt16LE(pos + 10);
    const expectedCrc = buf.readUInt32LE(pos + 16);
    const compSize = buf.readUInt32LE(pos + 20);
    const uncompSize = buf.readUInt32LE(pos + 24);
    const nameLen = buf.readUInt16LE(pos + 28);
    const extraLen = buf.readUInt16LE(pos + 30);
    const commentLen = buf.readUInt16LE(pos + 32);
    const localOffset = buf.readUInt32LE(pos + 42);

    if (compSize === 0xffffffff || uncompSize === 0xffffffff || localOffset === 0xffffffff) {
      throw new Error('Unsupported ZIP64 entry');
    }

    const nameEnd = pos + 46 + nameLen;
    const nextPos = nameEnd + extraLen + commentLen;
    if (nameEnd > cdEnd || nextPos > cdEnd) {
      throw new Error('Invalid ZIP archive: Central Directory entry out of bounds');
    }
    const rawName = buf.subarray(pos + 46, nameEnd).toString('utf8');
    pos = nextPos;

    // Skip directory entries
    if (rawName.endsWith('/')) continue;
    const safeName = validateZipEntryName(rawName);

    if (uncompSize > MAX_ZIP_ENTRY_BYTES) {
      throw new Error(`ZIP entry "${safeName}" exceeds max size (${MAX_ZIP_ENTRY_BYTES} bytes)`);
    }
    if (totalDecompressed + uncompSize > MAX_ZIP_TOTAL_BYTES) {
      throw new Error(`ZIP archive exceeds max total decompressed size (${MAX_ZIP_TOTAL_BYTES} bytes)`);
    }

    if (localOffset + 30 > buf.length || buf.readUInt32LE(localOffset) !== 0x04034b50) {
      throw new Error(`Invalid ZIP archive: bad Local File Header for "${safeName}"`);
    }
    const lfhNameLen = buf.readUInt16LE(localOffset + 26);
    const lfhExtraLen = buf.readUInt16LE(localOffset + 28);
    const dataStart = localOffset + 30 + lfhNameLen + lfhExtraLen;
    if (dataStart + compSize > buf.length) {
      throw new Error(`Invalid ZIP archive: entry "${safeName}" data out of bounds`);
    }
    const compSlice = buf.subarray(dataStart, dataStart + compSize);

    let raw: Buffer;
    if (method === 0) {
      raw = Buffer.from(compSlice);
    } else if (method === 8) {
      raw = zlib.inflateRawSync(compSlice, { maxOutputLength: MAX_ZIP_ENTRY_BYTES });
    } else {
      throw new Error(`Unsupported ZIP compression method ${method} for "${safeName}"`);
    }

    if (raw.length !== uncompSize) {
      throw new Error(
        `Invalid ZIP archive: entry "${safeName}" size mismatch (expected ${uncompSize}, got ${raw.length})`
      );
    }
    totalDecompressed += raw.length;
    if (totalDecompressed > MAX_ZIP_TOTAL_BYTES) {
      throw new Error(`ZIP archive exceeds max total decompressed size (${MAX_ZIP_TOTAL_BYTES} bytes)`);
    }

    if ((expectedCrc !== 0 || raw.length > 0) && crc32(raw) !== expectedCrc) {
      throw new Error(`ZIP CRC32 mismatch for "${safeName}"`);
    }
    result.set(safeName, raw);
  }

  return result;
}

// ---------------------------------------------------------------------------
// URL matching & helpers
// ---------------------------------------------------------------------------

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

export function matchesHarUrl(url: string, pattern: string | RegExp): boolean {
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

function isHttpUrl(url: string): boolean {
  return /^https?:\/\//i.test(url);
}

const HOP_BY_HOP_HEADERS = new Set([
  'content-encoding',
  'transfer-encoding',
  'content-length',
  'connection',
  'keep-alive',
  'proxy-connection',
  'te',
  'trailer',
  'upgrade',
]);

const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);

function isTextMimeType(mimeType: string): boolean {
  const lower = mimeType.toLowerCase().split(';')[0].trim();
  if (!lower) return true;
  if (lower.startsWith('text/')) return true;
  if (
    lower === 'application/json' ||
    lower === 'application/javascript' ||
    lower === 'application/ecmascript' ||
    lower === 'application/xml' ||
    lower === 'application/xhtml+xml' ||
    lower === 'application/x-www-form-urlencoded' ||
    lower === 'image/svg+xml'
  ) {
    return true;
  }
  if (lower.endsWith('+json') || lower.endsWith('+xml')) return true;
  return false;
}

function mimeToExt(mimeType: string): string {
  const lower = mimeType.toLowerCase().split(';')[0].trim();
  switch (lower) {
    case 'text/html':
      return 'html';
    case 'text/css':
      return 'css';
    case 'text/plain':
      return 'txt';
    case 'text/javascript':
    case 'application/javascript':
      return 'js';
    case 'application/json':
      return 'json';
    case 'application/xml':
    case 'text/xml':
      return 'xml';
    case 'image/png':
      return 'png';
    case 'image/jpeg':
      return 'jpg';
    case 'image/gif':
      return 'gif';
    case 'image/webp':
      return 'webp';
    case 'image/svg+xml':
      return 'svg';
    case 'application/pdf':
      return 'pdf';
    case 'font/woff2':
      return 'woff2';
    case 'font/woff':
      return 'woff';
    default:
      if (lower.endsWith('+json')) return 'json';
      if (lower.endsWith('+xml')) return 'xml';
      return 'bin';
  }
}

function parseQueryString(url: string): HarQueryParam[] {
  try {
    const u = new URL(url);
    const params: HarQueryParam[] = [];
    u.searchParams.forEach((value, name) => {
      params.push({ name, value });
    });
    return params;
  } catch {
    return [];
  }
}

function parseCookieHeader(cookieHeader: string | undefined): HarCookie[] {
  if (!cookieHeader) return [];
  const out: HarCookie[] = [];
  for (const part of cookieHeader.split(';')) {
    const idx = part.indexOf('=');
    if (idx < 0) continue;
    const name = part.slice(0, idx).trim();
    const value = part.slice(idx + 1).trim();
    if (name) out.push({ name, value });
  }
  return out;
}

function parseSetCookieHeaders(headers: HarHeader[]): HarCookie[] {
  const out: HarCookie[] = [];
  for (const h of headers) {
    if (h.name.toLowerCase() !== 'set-cookie') continue;
    for (const line of h.value.split('\n')) {
      const first = line.split(';')[0] ?? '';
      const idx = first.indexOf('=');
      if (idx < 0) continue;
      const name = first.slice(0, idx).trim();
      const value = first.slice(idx + 1).trim();
      if (name) out.push({ name, value });
    }
  }
  return out;
}

function headersRecordToHar(record: Record<string, string>): HarHeader[] {
  const out: HarHeader[] = [];
  for (const [name, value] of Object.entries(record)) {
    if (name.toLowerCase() === 'set-cookie' && value.includes('\n')) {
      for (const line of value.split('\n')) {
        if (line) out.push({ name, value: line });
      }
    } else {
      out.push({ name, value: String(value) });
    }
  }
  return out;
}

function getHeaderValue(headers: HarHeader[], name: string): string | undefined {
  const lower = name.toLowerCase();
  for (const h of headers) {
    if (h.name.toLowerCase() === lower) return h.value;
  }
  return undefined;
}

async function atomicWriteFile(targetPath: string, data: Buffer | string): Promise<void> {
  const dir = path.dirname(targetPath);
  await fs.mkdir(dir, { recursive: true });
  const tmpPath = path.join(dir, `${path.basename(targetPath)}.playright-${process.pid}-${randomUUID()}.tmp`);
  try {
    await fs.writeFile(tmpPath, data);
    await fs.rename(tmpPath, targetPath);
  } catch (err) {
    await fs.unlink(tmpPath).catch(() => undefined);
    throw err;
  }
}

// ---------------------------------------------------------------------------
// HAR Replay (`HarRouter`)
// ---------------------------------------------------------------------------

interface ParsedHarUrl {
  withoutHash: string;
  base: string;
  sortedQuery: string;
}

function parseUrlForMatch(rawUrl: string): ParsedHarUrl {
  try {
    const u = new URL(rawUrl);
    u.hash = '';
    const withoutHash = u.toString();
    const base = `${u.origin}${u.pathname}`;
    const pairs = [...u.searchParams.entries()].sort((a, b) =>
      a[0] === b[0] ? (a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0) : a[0] < b[0] ? -1 : 1
    );
    const sortedQuery = pairs.map(([k, v]) => `${k}=${v}`).join('&');
    return { withoutHash, base, sortedQuery };
  } catch {
    const noHash = rawUrl.split('#')[0] ?? rawUrl;
    const [base, qs = ''] = noHash.split('?');
    return { withoutHash: noHash, base, sortedQuery: qs };
  }
}

function postDataMatches(
  reqPostData: string | null,
  reqContentType: string | undefined,
  entryPostData: HarPostData | undefined
): boolean {
  const reqText = reqPostData ?? '';
  const entryText = entryPostData?.text ?? '';
  if (!reqText && !entryText) return true;
  if (reqText === entryText) return true;
  if (!reqText || !entryText) return false;

  const ct = (reqContentType ?? entryPostData?.mimeType ?? '').toLowerCase();
  if (ct.includes('application/x-www-form-urlencoded')) {
    const a = [...new URLSearchParams(reqText).entries()].sort().map((p) => `${p[0]}=${p[1]}`).join('&');
    const b = [...new URLSearchParams(entryText).entries()].sort().map((p) => `${p[0]}=${p[1]}`).join('&');
    if (a === b) return true;
  }
  if (ct.includes('application/json')) {
    try {
      if (JSON.stringify(JSON.parse(reqText)) === JSON.stringify(JSON.parse(entryText))) {
        return true;
      }
    } catch {
      // Not valid JSON
    }
  }
  return false;
}

function headerMatchScore(reqHeaders: Record<string, string>, entryHeaders: HarHeader[]): number {
  const reqLower = new Map<string, string>();
  for (const [k, v] of Object.entries(reqHeaders)) {
    reqLower.set(k.toLowerCase(), v);
  }
  let score = 0;
  for (const h of entryHeaders) {
    const name = h.name.toLowerCase();
    const val = reqLower.get(name);
    if (val !== undefined && val === h.value) {
      score += 1;
    }
  }
  return score;
}

export class HarRouter {
  private readonly harPath: string;
  private readonly harDir: string;
  private readonly entries: HarEntry[];
  private readonly parsedUrls: ParsedHarUrl[];
  private readonly zipFiles: Map<string, Buffer> | null;
  private readonly notFound: 'abort' | 'fallback';
  private readonly usedIndices: Set<number> = new Set();

  private constructor(
    harPath: string,
    entries: HarEntry[],
    zipFiles: Map<string, Buffer> | null,
    notFound: 'abort' | 'fallback'
  ) {
    this.harPath = harPath;
    this.harDir = path.dirname(harPath);
    this.entries = entries;
    this.parsedUrls = entries.map((e) => parseUrlForMatch(e.request?.url ?? ''));
    this.zipFiles = zipFiles;
    this.notFound = notFound;
  }

  static async create(harFilePath: string, options?: RouteFromHAROptions): Promise<HarRouter> {
    const resolved = path.resolve(harFilePath);
    const raw = await fs.readFile(resolved);
    let zipFiles: Map<string, Buffer> | null = null;
    let harJson: string;

    const isZip =
      resolved.toLowerCase().endsWith('.zip') ||
      (raw.length >= 4 && raw[0] === 0x50 && raw[1] === 0x4b && raw[2] === 0x03 && raw[3] === 0x04);

    if (isZip) {
      zipFiles = readZipArchive(raw);
      let harBuf = zipFiles.get('har.har');
      if (!harBuf) {
        for (const [name, data] of zipFiles.entries()) {
          if (name.toLowerCase().endsWith('.har')) {
            harBuf = data;
            break;
          }
        }
      }
      if (!harBuf) {
        throw new Error(`No .har file found inside ZIP archive: ${resolved}`);
      }
      harJson = harBuf.toString('utf8');
    } else {
      harJson = raw.toString('utf8');
    }

    let parsed: HarFile;
    try {
      parsed = JSON.parse(harJson) as HarFile;
    } catch (err) {
      throw new Error(`Failed to parse HAR file "${resolved}": ${err instanceof Error ? err.message : String(err)}`);
    }
    const entries = Array.isArray(parsed?.log?.entries) ? parsed.log.entries : [];
    return new HarRouter(resolved, entries, zipFiles, options?.notFound ?? 'abort');
  }

  private findMatchingEntryIndex(
    url: string,
    method: string,
    headers: Record<string, string>,
    postData: string | null
  ): number {
    const reqUrl = parseUrlForMatch(url);
    const reqMethod = method.toUpperCase();
    const reqContentType = Object.entries(headers).find(
      ([k]) => k.toLowerCase() === 'content-type'
    )?.[1];

    const candidates: Array<{ index: number; exactUrl: boolean; headerScore: number }> = [];

    for (let i = 0; i < this.entries.length; i++) {
      const entry = this.entries[i];
      if (!entry?.request) continue;
      if ((entry.request.method ?? 'GET').toUpperCase() !== reqMethod) continue;

      const entryUrl = this.parsedUrls[i];
      if (entryUrl.base !== reqUrl.base) continue;
      if (entryUrl.sortedQuery !== reqUrl.sortedQuery) continue;

      if (reqMethod !== 'GET' && reqMethod !== 'HEAD') {
        if (!postDataMatches(postData, reqContentType, entry.request.postData)) continue;
      }

      const exactUrl = entryUrl.withoutHash === reqUrl.withoutHash;
      const hScore = headerMatchScore(headers, entry.request.headers ?? []);
      candidates.push({ index: i, exactUrl, headerScore: hScore });
    }

    if (candidates.length === 0) return -1;

    // Prefer exact URL string match if any exist, then highest header score.
    const hasExactUrl = candidates.some((c) => c.exactUrl);
    const urlFiltered = hasExactUrl ? candidates.filter((c) => c.exactUrl) : candidates;
    let bestScore = -1;
    for (const c of urlFiltered) {
      if (c.headerScore > bestScore) bestScore = c.headerScore;
    }
    const bestCandidates = urlFiltered.filter((c) => c.headerScore === bestScore);

    // Sequential replay: pick the first unused matching entry; once all have been
    // served, repeat the last matching entry (matching Playwright's HarBackend).
    for (const c of bestCandidates) {
      if (!this.usedIndices.has(c.index)) {
        this.usedIndices.add(c.index);
        return c.index;
      }
    }
    return bestCandidates[bestCandidates.length - 1].index;
  }

  private lookupWithRedirects(
    url: string,
    method: string,
    headers: Record<string, string>,
    postData: string | null
  ): HarEntry | null {
    let curUrl = url;
    let curMethod = method.toUpperCase();
    let curPostData = postData;
    let lastEntry: HarEntry | null = null;
    const visitedUrls = new Set<string>();

    for (let hop = 0; hop < 20; hop++) {
      const visitKey = `${curMethod} ${parseUrlForMatch(curUrl).withoutHash}`;
      if (visitedUrls.has(visitKey)) {
        return lastEntry;
      }
      visitedUrls.add(visitKey);
      const idx = this.findMatchingEntryIndex(curUrl, curMethod, headers, curPostData);
      if (idx < 0) {
        return lastEntry;
      }
      const entry = this.entries[idx];
      lastEntry = entry;

      const status = entry.response?.status ?? 0;
      if (!REDIRECT_STATUSES.has(status)) {
        return entry;
      }
      const location =
        getHeaderValue(entry.response?.headers ?? [], 'location') ||
        entry.response?.redirectURL ||
        '';
      if (!location) {
        return entry;
      }

      let nextUrl: string;
      try {
        nextUrl = new URL(location, curUrl).toString();
      } catch {
        return entry;
      }

      if (
        ((status === 301 || status === 302) && curMethod === 'POST') ||
        (status === 303 && curMethod !== 'GET' && curMethod !== 'HEAD')
      ) {
        curMethod = 'GET';
        curPostData = null;
      }
      curUrl = nextUrl;
    }

    return lastEntry;
  }

  private async resolveResponseBody(content: HarContent | undefined): Promise<Buffer> {
    if (!content) return Buffer.alloc(0);

    if (typeof content._file === 'string' && content._file.length > 0) {
      const safeFile = validateZipEntryName(content._file);
      if (this.zipFiles) {
        const fromZip = this.zipFiles.get(safeFile);
        if (!fromZip) {
          throw new Error(`HAR ZIP archive "${this.harPath}" is missing attached file "${safeFile}"`);
        }
        return fromZip;
      }
      const diskPath = path.resolve(this.harDir, safeFile);
      const baseWithSep = this.harDir.endsWith(path.sep) ? this.harDir : this.harDir + path.sep;
      if (!diskPath.startsWith(baseWithSep)) {
        throw new Error(`Invalid HAR external file path: ${content._file}`);
      }
      return await fs.readFile(diskPath);
    }

    if (typeof content.text === 'string') {
      if (content.encoding === 'base64') {
        return Buffer.from(content.text, 'base64');
      }
      return Buffer.from(content.text, 'utf8');
    }

    return Buffer.alloc(0);
  }

  async handleRoute(route: Route, request: Request): Promise<void> {
    const url = request.url();
    if (!isHttpUrl(url)) {
      await route.fallback();
      return;
    }

    const entry = this.lookupWithRedirects(
      url,
      request.method(),
      request.headers(),
      request.postData()
    );

    if (!entry) {
      if (this.notFound === 'fallback') {
        await route.fallback();
      } else {
        await route.abort();
      }
      return;
    }

    const res = entry.response;
    if (!res || res._failureText || res.status <= 0) {
      await route.abort();
      return;
    }

    const headers: Record<string, string> = {};
    for (const h of res.headers ?? []) {
      const lower = h.name.toLowerCase();
      if (HOP_BY_HOP_HEADERS.has(lower)) continue;
      if (lower in headers) {
        headers[lower] = lower === 'set-cookie' ? `${headers[lower]}\n${h.value}` : `${headers[lower]}, ${h.value}`;
      } else {
        headers[lower] = h.value;
      }
    }

    const mimeType = res.content?.mimeType;
    if (!('content-type' in headers) && mimeType && mimeType !== 'x-unknown') {
      headers['content-type'] = mimeType;
    }

    const body = await this.resolveResponseBody(res.content);
    await route.fulfill({
      status: res.status,
      headers,
      body,
    });
  }
}

// ---------------------------------------------------------------------------
// HAR Recording (`HarRecorder`)
// ---------------------------------------------------------------------------

export interface HarRecorderConfig {
  path: string;
  mode: 'full' | 'minimal';
  content: 'embed' | 'attach' | 'omit';
  urlFilter?: string | RegExp;
  browserName?: string;
}

interface RecordedItem {
  entry: HarEntry;
  body?: Buffer;
  mimeType: string;
}

export class HarRecorder {
  private readonly targetPath: string;
  private readonly mode: 'full' | 'minimal';
  private readonly contentMode: 'embed' | 'attach' | 'omit';
  private readonly urlFilter?: string | RegExp;
  private readonly browserName: string;
  private readonly items: RecordedItem[] = [];
  private readonly pendingCaptures: Set<Promise<void>> = new Set();
  private flushPromise: Promise<void> | null = null;

  constructor(config: HarRecorderConfig) {
    this.targetPath = path.resolve(config.path);
    this.mode = config.mode;
    this.contentMode = config.content;
    this.urlFilter = config.urlFilter;
    this.browserName = config.browserName ?? 'chromium';
  }

  static fromRecordHarOptions(
    options: RecordHarOptions,
    baseDir?: string,
    browserName?: string
  ): HarRecorder {
    const resolvedPath = baseDir ? path.resolve(baseDir, options.path) : path.resolve(options.path);
    const isZip = resolvedPath.toLowerCase().endsWith('.zip');
    const content: 'embed' | 'attach' | 'omit' = options.omitContent
      ? 'omit'
      : options.content ?? (isZip ? 'attach' : 'embed');
    return new HarRecorder({
      path: resolvedPath,
      mode: options.mode ?? 'full',
      content,
      urlFilter: options.urlFilter,
      browserName,
    });
  }

  static fromRouteUpdateOptions(
    harPath: string,
    options?: RouteFromHAROptions,
    browserName?: string
  ): HarRecorder {
    const resolvedPath = path.resolve(harPath);
    const isZip = resolvedPath.toLowerCase().endsWith('.zip');
    const content: 'embed' | 'attach' = options?.updateContent ?? (isZip ? 'attach' : 'embed');
    return new HarRecorder({
      path: resolvedPath,
      mode: options?.updateMode ?? 'minimal',
      content,
      urlFilter: options?.url,
      browserName,
    });
  }

  private buildEntry(params: {
    startedDateTime: string;
    time: number;
    url: string;
    method: string;
    requestHeaders: Record<string, string>;
    postData: string | null;
    status: number;
    statusText: string;
    responseHeaders: Record<string, string>;
    body?: Buffer;
  }): RecordedItem {
    const reqHeadersHar = headersRecordToHar(params.requestHeaders);
    const resHeadersHar = headersRecordToHar(params.responseHeaders);
    const reqContentType = getHeaderValue(reqHeadersHar, 'content-type') ?? '';
    const resContentType = getHeaderValue(resHeadersHar, 'content-type') ?? 'application/octet-stream';
    const mimeType = resContentType.split(';')[0].trim() || 'application/octet-stream';
    const redirectURL = getHeaderValue(resHeadersHar, 'location') ?? '';

    const isMinimal = this.mode === 'minimal';
    const bodySize = params.body ? params.body.length : 0;
    const postDataSize = params.postData ? Buffer.byteLength(params.postData, 'utf8') : 0;

    const harRequest: HarRequest = {
      method: params.method.toUpperCase(),
      url: params.url,
      httpVersion: 'HTTP/1.1',
      cookies: isMinimal ? [] : parseCookieHeader(getHeaderValue(reqHeadersHar, 'cookie')),
      headers: reqHeadersHar,
      queryString: parseQueryString(params.url),
      headersSize: -1,
      bodySize: params.postData ? postDataSize : -1,
    };
    if (params.postData !== null && params.postData !== undefined && params.postData.length > 0) {
      harRequest.postData = {
        mimeType: reqContentType || 'application/octet-stream',
        text: params.postData,
      };
    }

    const harResponse: HarResponse = {
      status: params.status,
      statusText: params.statusText,
      httpVersion: 'HTTP/1.1',
      cookies: isMinimal ? [] : parseSetCookieHeaders(resHeadersHar),
      headers: resHeadersHar,
      content: {
        size: bodySize,
        mimeType,
      },
      redirectURL,
      headersSize: -1,
      bodySize: isMinimal ? -1 : bodySize,
    };

    const entry: HarEntry = {
      startedDateTime: params.startedDateTime,
      time: isMinimal ? -1 : params.time,
      request: harRequest,
      response: harResponse,
      cache: {},
      timings: isMinimal
        ? { send: -1, wait: -1, receive: -1 }
        : { send: 0, wait: params.time, receive: 0 },
    };

    return { entry, body: params.body, mimeType };
  }

  /** Used by `routeFromHAR(path, { update: true })` to record live traffic via route interception. */
  async handleUpdateRoute(route: Route, request: Request): Promise<void> {
    const url = request.url();
    if (!isHttpUrl(url)) {
      await route.fallback();
      return;
    }

    const startedMs = Date.now();
    const startedDateTime = new Date(startedMs).toISOString();
    let response;
    try {
      response = await route.fetch();
    } catch {
      await route.abort();
      return;
    }

    const body = Buffer.from(await response.body());
    const elapsed = Math.max(0, Date.now() - startedMs);

    const item = this.buildEntry({
      startedDateTime,
      time: elapsed,
      url,
      method: request.method(),
      requestHeaders: request.headers(),
      postData: request.postData(),
      status: response.status(),
      statusText: response.statusText(),
      responseHeaders: response.headers(),
      body,
    });
    this.items.push(item);

    await route.fulfill({ response, body });
  }

  /** Used by `recordHar` on `BrowserContext` to capture network responses. */
  recordResponseEvent(response: Response): void {
    const url = response.url();
    if (!isHttpUrl(url)) return;
    if (this.urlFilter && !matchesHarUrl(url, this.urlFilter)) return;

    const req = response.request();
    const startedDateTime = new Date().toISOString();

    const item = this.buildEntry({
      startedDateTime,
      time: 0,
      url,
      method: req.method(),
      requestHeaders: req.headers(),
      postData: req.postData(),
      status: response.status(),
      statusText: response.statusText(),
      responseHeaders: response.headers(),
    });
    this.items.push(item);

    if (this.contentMode !== 'omit') {
      const p = response
        .body()
        .then((raw) => {
          const buf = Buffer.from(raw);
          item.body = buf;
          item.entry.response.content.size = buf.length;
          if (this.mode === 'full') {
            item.entry.response.bodySize = buf.length;
          }
        })
        .catch(() => {
          // Body may be unavailable for redirects, 204/304, or already-navigated responses.
        })
        .finally(() => {
          this.pendingCaptures.delete(p);
        });
      this.pendingCaptures.add(p);
    }
  }

  async flush(): Promise<void> {
    if (this.flushPromise) return this.flushPromise;
    this.flushPromise = this.writeArchive();
    return this.flushPromise;
  }

  private async writeArchive(): Promise<void> {
    if (this.pendingCaptures.size > 0) {
      await Promise.race([
        Promise.allSettled([...this.pendingCaptures]),
        new Promise<void>((resolve) => setTimeout(resolve, 5000)),
      ]);
    }

    const isZip = this.targetPath.toLowerCase().endsWith('.zip');
    const attachedFiles = new Map<string, Buffer>();
    const entries: HarEntry[] = [];

    for (const item of this.items) {
      const body = item.body;
      const content = item.entry.response.content;

      if (this.contentMode === 'omit' || !body) {
        content.size = body ? body.length : 0;
        delete content.text;
        delete content.encoding;
        delete content._file;
      } else if (this.contentMode === 'attach') {
        content.size = body.length;
        if (body.length > 0) {
          const hash = createHash('sha1').update(body).digest('hex');
          const ext = mimeToExt(item.mimeType);
          const fileName = `${hash}.${ext}`;
          content._file = fileName;
          delete content.text;
          delete content.encoding;
          attachedFiles.set(fileName, body);
        }
      } else {
        // 'embed'
        content.size = body.length;
        delete content._file;
        const looksText = isTextMimeType(item.mimeType) && !body.includes(0);
        const decoded = looksText ? body.toString('utf8') : null;
        if (decoded !== null && Buffer.from(decoded, 'utf8').equals(body)) {
          content.text = decoded;
          delete content.encoding;
        } else {
          content.text = body.toString('base64');
          content.encoding = 'base64';
        }
      }

      entries.push(item.entry);
    }

    const log: HarLog = {
      version: '1.2',
      creator: {
        name: 'PlayRight',
        version: '0.3.15',
      },
      ...(this.mode === 'full'
        ? { browser: { name: this.browserName, version: '' } }
        : {}),
      entries,
    };

    const harJson = JSON.stringify({ log }, null, 2);

    if (isZip) {
      const zipEntries: Array<{ name: string; data: Buffer }> = [
        { name: 'har.har', data: Buffer.from(harJson, 'utf8') },
      ];
      for (const [name, data] of attachedFiles.entries()) {
        zipEntries.push({ name, data });
      }
      const zipBuf = createZipArchive(zipEntries);
      await atomicWriteFile(this.targetPath, zipBuf);
    } else {
      const dir = path.dirname(this.targetPath);
      await fs.mkdir(dir, { recursive: true });
      for (const [name, data] of attachedFiles.entries()) {
        await atomicWriteFile(path.join(dir, name), data);
      }
      await atomicWriteFile(this.targetPath, harJson);
    }
  }
}
