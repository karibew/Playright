import { spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import net from 'node:net';
import path from 'node:path';
import tls from 'node:tls';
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
  ClientCertificate,
  Cookie,
  HttpCredentials,
  PlayRightUseOptions,
  ProxySettings,
  StorageState,
  StorageStateOptions,
} from './types.ts';

const REDIRECT_STATUSES = [301, 302, 303, 307, 308];
const MAX_PROXY_BYPASS_BYTES = 4096;
const MAX_SOCKS5_CRED_BYTES = 255;
const MAX_HTTP_HEADER_BYTES = 128 * 1024;
const MAX_HTTP_BODY_BYTES = 100 * 1024 * 1024;
const MAX_CONTENT_ENCODINGS = 5;
const MAX_INTERIM_RESPONSES = 16;
const PFX_DECODE_TIMEOUT_MS = 10_000;
const PFX_DECODE_MAX_STDOUT_BYTES = 10 * 1024 * 1024;
const RESOLVED_SYM = Symbol('playright.apiRequest.resolved');

const HTTP_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
// eslint-disable-next-line no-control-regex
const HTTP_HEADER_VALUE_RE = /^[\t\x20-\x7e\x80-\xff]*$/;
// eslint-disable-next-line no-control-regex
const INVALID_REQUEST_TARGET_RE = /[\x00-\x20\x7f\u0100-\uffff]/;

function removeHeader(headers: Record<string, string>, name: string): void {
  const lower = name.toLowerCase();
  for (const k of Object.keys(headers)) {
    if (k.toLowerCase() === lower) delete headers[k];
  }
}

function hasHeaderIn(headers: Record<string, string>, name: string): boolean {
  const lower = name.toLowerCase();
  return Object.keys(headers).some((k) => k.toLowerCase() === lower);
}

function assertNoHeaderControlChars(value: unknown, label: string): string {
  if (typeof value !== 'string') {
    throw new Error(`request.newContext: ${label} must be a string`);
  }
  if (!HTTP_HEADER_VALUE_RE.test(value)) {
    throw new Error(
      `request.newContext: ${label} must not contain CR, LF, or NUL control characters or non-Latin-1 characters`
    );
  }
  return value;
}

function assertValidHttpMethod(method: string): void {
  if (!HTTP_TOKEN_RE.test(method)) {
    throw new Error(`Invalid HTTP method: ${JSON.stringify(method)}`);
  }
}

function assertValidHttpHeader(name: string, value: string): void {
  if (!HTTP_TOKEN_RE.test(name)) {
    throw new Error(`Invalid HTTP header name: ${JSON.stringify(name)}`);
  }
  if (!HTTP_HEADER_VALUE_RE.test(value)) {
    throw new Error(`Invalid HTTP header value for "${name}"`);
  }
}

function assertValidHttpTargetUrl(targetUrl: URL): number {
  if (targetUrl.protocol !== 'http:' && targetUrl.protocol !== 'https:') {
    throw new Error(
      `Unsupported URL protocol "${targetUrl.protocol}" (expected http: or https:)`
    );
  }
  if (targetUrl.port !== '') {
    const port = Number(targetUrl.port);
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new Error(`Invalid URL port "${targetUrl.port}" (must be between 1 and 65535)`);
    }
    return port;
  }
  return targetUrl.protocol === 'https:' ? 443 : 80;
}

function validateMaxRedirects(value: unknown): number {
  if (typeof value !== 'number' || !Number.isInteger(value) || value < 0) {
    throw new Error(
      `request.newContext: maxRedirects must be a non-negative integer, got ${String(value)}`
    );
  }
  return value;
}

function stripIpv6Brackets(host: string): string {
  return host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
}

function formatHostForAuthority(hostname: string): string {
  // URL.hostname already wraps IPv6 addresses in brackets on Node & Bun.
  if (hostname.includes(':') && !hostname.startsWith('[')) {
    return `[${hostname}]`;
  }
  return hostname;
}

function matchGlobLinear(pattern: string, value: string): boolean {
  let p = 0;
  let v = 0;
  let starIdx = -1;
  let matchIdx = 0;
  while (v < value.length) {
    if (p < pattern.length && pattern[p] === '*') {
      starIdx = p;
      matchIdx = v;
      p++;
    } else if (p < pattern.length && pattern[p] === value[v]) {
      p++;
      v++;
    } else if (starIdx !== -1) {
      p = starIdx + 1;
      matchIdx++;
      v = matchIdx;
    } else {
      return false;
    }
  }
  while (p < pattern.length && pattern[p] === '*') {
    p++;
  }
  return p === pattern.length;
}

export interface ResolvedHttpCredentials {
  readonly [RESOLVED_SYM]?: true;
  username: string;
  password: string;
  origin?: string;
  send: 'unauthorized' | 'always';
}

function resolveHttpCredentials(creds: HttpCredentials | undefined): ResolvedHttpCredentials | undefined {
  if (creds === undefined) return undefined;
  if (!creds || typeof creds !== 'object') {
    throw new Error('request.newContext: httpCredentials must be an object');
  }
  const username = assertNoHeaderControlChars(creds.username, 'httpCredentials.username');
  const password = assertNoHeaderControlChars(creds.password, 'httpCredentials.password');
  const send = creds.send ?? 'unauthorized';
  if (send !== 'unauthorized' && send !== 'always') {
    throw new Error(
      `request.newContext: httpCredentials.send must be "unauthorized" or "always", got ${JSON.stringify(send)}`
    );
  }
  let origin: string | undefined;
  if (creds.origin !== undefined) {
    if (typeof creds.origin !== 'string' || !creds.origin.trim()) {
      throw new Error('request.newContext: httpCredentials.origin must be a valid http(s) URL');
    }
    let parsed: URL;
    try {
      parsed = new URL(creds.origin);
    } catch {
      throw new Error(`request.newContext: invalid httpCredentials.origin "${creds.origin}"`);
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      throw new Error(
        `request.newContext: httpCredentials.origin must use http: or https: protocol, got "${parsed.protocol}"`
      );
    }
    origin = parsed.origin;
  }
  return { [RESOLVED_SYM]: true, username, password, origin, send };
}

export interface ResolvedProxySettings {
  readonly [RESOLVED_SYM]?: true;
  protocol: 'http:' | 'https:' | 'socks5:';
  host: string;
  servername?: string;
  port: number;
  bypass?: string;
  username?: string;
  password?: string;
}

function resolveProxySettings(proxy: ProxySettings | undefined): ResolvedProxySettings | undefined {
  if (proxy === undefined) return undefined;
  if (!proxy || typeof proxy !== 'object') {
    throw new Error('request.newContext: proxy must be an object');
  }
  if (typeof proxy.server !== 'string' || proxy.server.length === 0) {
    throw new Error('request.newContext: proxy.server must be a non-empty string');
  }
  // Reject control chars, whitespace, and list delimiters.
  // eslint-disable-next-line no-control-regex
  if (/[\x00-\x1f\x7f\s;,]/.test(proxy.server)) {
    throw new Error('request.newContext: proxy.server contains invalid whitespace, control, or delimiter characters');
  }
  const hasScheme = proxy.server.includes('://');
  const rawUrl = hasScheme ? proxy.server : `http://${proxy.server}`;
  const authorityPart = rawUrl.slice(rawUrl.indexOf('://') + 3);
  if (authorityPart.includes('@')) {
    throw new Error('request.newContext: proxy.server must not include embedded credentials; use proxy.username and proxy.password');
  }
  if (/[/?#]/.test(authorityPart)) {
    throw new Error('request.newContext: proxy.server must not include a path, query, or fragment');
  }
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    throw new Error(`request.newContext: invalid proxy.server "${proxy.server}"`);
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:' && parsed.protocol !== 'socks5:') {
    throw new Error(
      `request.newContext: unsupported proxy.server protocol "${parsed.protocol}" (expected http:, https:, or socks5:)`
    );
  }
  if (parsed.username || parsed.password) {
    throw new Error('request.newContext: proxy.server must not include embedded credentials; use proxy.username and proxy.password');
  }
  if (!parsed.hostname) {
    throw new Error(`request.newContext: proxy.server is missing a host: "${proxy.server}"`);
  }
  let port: number;
  if (parsed.port !== '') {
    port = Number(parsed.port);
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new Error(`request.newContext: proxy.server port must be between 1 and 65535, got "${parsed.port}"`);
    }
  } else {
    // Reject explicit `:0` that URL may normalize or keep as empty in edge cases.
    if (/:0$/.test(authorityPart)) {
      throw new Error('request.newContext: proxy.server port must be between 1 and 65535');
    }
    port = parsed.protocol === 'https:' ? 443 : parsed.protocol === 'socks5:' ? 1080 : 80;
  }
  let bypass: string | undefined;
  if (proxy.bypass !== undefined) {
    if (typeof proxy.bypass !== 'string') {
      throw new Error('request.newContext: proxy.bypass must be a string');
    }
    // eslint-disable-next-line no-control-regex
    if (/[\x00-\x1f\x7f]/.test(proxy.bypass)) {
      throw new Error('request.newContext: proxy.bypass must not contain control characters');
    }
    if (Buffer.byteLength(proxy.bypass, 'utf8') > MAX_PROXY_BYPASS_BYTES) {
      throw new Error(`request.newContext: proxy.bypass exceeds maximum length of ${MAX_PROXY_BYPASS_BYTES} bytes`);
    }
    bypass = proxy.bypass;
  }
  const username =
    proxy.username !== undefined
      ? assertNoHeaderControlChars(proxy.username, 'proxy.username')
      : undefined;
  const password =
    proxy.password !== undefined
      ? assertNoHeaderControlChars(proxy.password, 'proxy.password')
      : undefined;
  if (parsed.protocol === 'socks5:') {
    if (username !== undefined && Buffer.byteLength(username, 'utf8') > MAX_SOCKS5_CRED_BYTES) {
      throw new Error('request.newContext: SOCKS5 proxy.username must be at most 255 UTF-8 bytes');
    }
    if (password !== undefined && Buffer.byteLength(password, 'utf8') > MAX_SOCKS5_CRED_BYTES) {
      throw new Error('request.newContext: SOCKS5 proxy.password must be at most 255 UTF-8 bytes');
    }
  }
  const host = stripIpv6Brackets(parsed.hostname);
  const servername = net.isIP(host) ? undefined : host;
  return {
    [RESOLVED_SYM]: true,
    protocol: parsed.protocol,
    host,
    servername,
    port,
    bypass,
    username,
    password,
  };
}

export function shouldBypassProxy(targetUrl: URL, bypass?: string): boolean {
  if (!bypass) return false;
  const targetProto = targetUrl.protocol.slice(0, -1).toLowerCase();
  const targetHost = stripIpv6Brackets(targetUrl.hostname).toLowerCase();
  const targetPort = targetUrl.port || (targetUrl.protocol === 'https:' ? '443' : '80');

  for (const rawRule of bypass.split(/[,;]/)) {
    const rule = rawRule.trim().toLowerCase();
    if (!rule || rule === '<-loopback>') continue;
    if (rule === '*') return true;
    if (rule === '<local>') {
      if (
        (!targetHost.includes('.') && !targetHost.includes(':')) ||
        targetHost === '127.0.0.1' ||
        targetHost === '::1' ||
        targetHost === 'localhost'
      ) {
        return true;
      }
      continue;
    }

    let rest = rule;
    const schemeSep = rest.indexOf('://');
    if (schemeSep >= 0) {
      const ruleScheme = rest.slice(0, schemeSep);
      if (ruleScheme !== targetProto) continue;
      rest = rest.slice(schemeSep + 3);
    }

    let ruleHost: string;
    let rulePort: string | undefined;
    if (rest.startsWith('[')) {
      const closeIdx = rest.indexOf(']');
      if (closeIdx < 0) continue;
      ruleHost = rest.slice(1, closeIdx);
      const tail = rest.slice(closeIdx + 1);
      if (tail.startsWith(':')) {
        rulePort = tail.slice(1);
      } else if (tail.length > 0) {
        continue;
      }
    } else {
      const firstColon = rest.indexOf(':');
      const lastColon = rest.lastIndexOf(':');
      if (firstColon >= 0 && firstColon === lastColon) {
        ruleHost = rest.slice(0, firstColon);
        rulePort = rest.slice(firstColon + 1);
      } else {
        ruleHost = rest;
      }
    }

    if (rulePort !== undefined && rulePort !== targetPort) continue;
    if (!ruleHost) continue;

    if (ruleHost === targetHost) return true;
    if (ruleHost.startsWith('.')) {
      if (targetHost.endsWith(ruleHost) || targetHost === ruleHost.slice(1)) {
        return true;
      }
      continue;
    }
    if (ruleHost.includes('*')) {
      if (matchGlobLinear(ruleHost, targetHost)) return true;
    }
  }
  return false;
}

export interface ResolvedClientCertificate {
  origin: string;
  cert?: Buffer;
  key?: Buffer;
  pfx?: Buffer;
  passphrase?: string;
}

function zeroResolvedClientCertificates(certs: ResolvedClientCertificate[]): void {
  for (const cert of certs) {
    cert.cert?.fill(0);
    cert.key?.fill(0);
    cert.pfx?.fill(0);
    cert.cert = undefined;
    cert.key = undefined;
    cert.pfx = undefined;
    cert.passphrase = undefined;
  }
}

async function resolveClientCertificates(
  entries: ClientCertificate[] | undefined,
  configDir: string
): Promise<ResolvedClientCertificate[]> {
  if (entries === undefined) return [];
  if (!Array.isArray(entries)) {
    throw new Error('request.newContext: clientCertificates must be an array');
  }
  const resolved: ResolvedClientCertificate[] = [];
  try {
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i];
      if (!entry || typeof entry !== 'object') {
        throw new Error(`request.newContext: clientCertificates[${i}] must be an object`);
      }
      if (typeof entry.origin !== 'string' || !entry.origin.trim()) {
        throw new Error(`request.newContext: clientCertificates[${i}].origin must be a non-empty https: URL`);
      }
      let parsedOrigin: URL;
      try {
        parsedOrigin = new URL(entry.origin);
      } catch {
        throw new Error(`request.newContext: clientCertificates[${i}].origin is not a valid URL`);
      }
      if (parsedOrigin.protocol !== 'https:') {
        throw new Error(
          `request.newContext: clientCertificates[${i}].origin must use https: protocol, got "${parsedOrigin.protocol}"`
        );
      }

      const hasCertPath = entry.certPath !== undefined;
      const hasCert = entry.cert !== undefined;
      const hasKeyPath = entry.keyPath !== undefined;
      const hasKey = entry.key !== undefined;
      const hasPfxPath = entry.pfxPath !== undefined;
      const hasPfx = entry.pfx !== undefined;

      const hasPem = hasCertPath || hasCert || hasKeyPath || hasKey;
      const hasPfxAny = hasPfxPath || hasPfx;

      if (hasPem && hasPfxAny) {
        throw new Error(
          `request.newContext: clientCertificates[${i}] cannot specify both PEM (cert/key) and PFX (pfx/pfxPath)`
        );
      }
      if (!hasPem && !hasPfxAny) {
        throw new Error(
          `request.newContext: clientCertificates[${i}] must specify either PEM (cert/certPath + key/keyPath) or PFX (pfx/pfxPath)`
        );
      }
      if (hasCertPath && hasCert) {
        throw new Error(
          `request.newContext: clientCertificates[${i}] cannot specify both cert and certPath`
        );
      }
      if (hasKeyPath && hasKey) {
        throw new Error(
          `request.newContext: clientCertificates[${i}] cannot specify both key and keyPath`
        );
      }
      if (hasPfxPath && hasPfx) {
        throw new Error(
          `request.newContext: clientCertificates[${i}] cannot specify both pfx and pfxPath`
        );
      }
      if (entry.passphrase !== undefined && typeof entry.passphrase !== 'string') {
        throw new Error(`request.newContext: clientCertificates[${i}].passphrase must be a string`);
      }

      const toBuffer = (val: unknown, field: string): Buffer => {
        if (val instanceof Uint8Array) {
          // Copy so `dispose()` zeroing never mutates the caller's buffer.
          return Buffer.from(val);
        }
        throw new Error(
          `request.newContext: clientCertificates[${i}].${field} must be a Buffer or Uint8Array`
        );
      };

      const readSecretFile = async (filePath: unknown, field: string): Promise<Buffer> => {
        if (typeof filePath !== 'string' || !filePath.trim()) {
          throw new Error(`request.newContext: clientCertificates[${i}].${field} must be a non-empty string path`);
        }
        const abs = path.resolve(configDir, filePath);
        try {
          return Buffer.from(await fs.readFile(abs));
        } catch (err) {
          const code = (err as NodeJS.ErrnoException)?.code;
          throw new Error(
            `request.newContext: failed to read clientCertificates[${i}].${field} "${abs}"${code ? ` (${code})` : ''}`
          );
        }
      };

      if (hasPem) {
        if (!hasCert && !hasCertPath) {
          throw new Error(
            `request.newContext: clientCertificates[${i}] PEM entry requires cert or certPath`
          );
        }
        if (!hasKey && !hasKeyPath) {
          throw new Error(
            `request.newContext: clientCertificates[${i}] PEM entry requires key or keyPath`
          );
        }
        const cert = hasCert
          ? toBuffer(entry.cert, 'cert')
          : await readSecretFile(entry.certPath, 'certPath');
        let key: Buffer;
        try {
          key = hasKey
            ? toBuffer(entry.key, 'key')
            : await readSecretFile(entry.keyPath, 'keyPath');
        } catch (err) {
          cert.fill(0);
          throw err;
        }
        resolved.push({
          origin: parsedOrigin.origin,
          cert,
          key,
          ...(entry.passphrase !== undefined ? { passphrase: entry.passphrase } : {}),
        });
      } else {
        const pfx = hasPfx
          ? toBuffer(entry.pfx, 'pfx')
          : await readSecretFile(entry.pfxPath, 'pfxPath');
        if ('Bun' in globalThis) {
          // Bun's `node:tls` currently ignores `pfx` options; decode PKCS#12 to PEM in memory
          // via `openssl pkcs12 -nodes -passin fd:3` (no secrets in argv, env, or disk).
          let decoded: { cert: Buffer; key: Buffer };
          try {
            decoded = await decodePfxForBun(pfx, entry.passphrase ?? '', i);
          } finally {
            pfx.fill(0);
          }
          resolved.push({
            origin: parsedOrigin.origin,
            cert: decoded.cert,
            key: decoded.key,
          });
        } else {
          resolved.push({
            origin: parsedOrigin.origin,
            pfx,
            ...(entry.passphrase !== undefined ? { passphrase: entry.passphrase } : {}),
          });
        }
      }
    }
    return resolved;
  } catch (err) {
    zeroResolvedClientCertificates(resolved);
    throw err;
  }
}

function orderCertChainForKey(certs: string[], keyPem: string): string[] {
  if (certs.length <= 1) return certs;
  try {
    const keyPubDer = crypto
      .createPublicKey(keyPem)
      .export({ type: 'spki', format: 'der' });
    const leafIdx = certs.findIndex((c) => {
      try {
        const certPubDer = crypto
          .createPublicKey(c)
          .export({ type: 'spki', format: 'der' });
        return Buffer.compare(keyPubDer, certPubDer) === 0;
      } catch {
        return false;
      }
    });
    if (leafIdx > 0) {
      return [certs[leafIdx], ...certs.slice(0, leafIdx), ...certs.slice(leafIdx + 1)];
    }
  } catch {
    // Fall back to existing order if public key comparison is unavailable.
  }
  return certs;
}

async function decodePfxForBun(
  pfx: Buffer,
  passphrase: string,
  index: number
): Promise<{ cert: Buffer; key: Buffer }> {
  if (/[\r\n\0]/.test(passphrase)) {
    throw new Error(
      `request.newContext: clientCertificates[${index}].passphrase must not contain CR, LF, or NUL characters`
    );
  }
  return new Promise<{ cert: Buffer; key: Buffer }>((resolve, reject) => {
    let child;
    try {
      child = spawn('openssl', ['pkcs12', '-nodes', '-passin', 'fd:3'], {
        stdio: ['pipe', 'pipe', 'pipe', 'pipe'],
      });
    } catch {
      reject(
        new Error(
          `request.newContext: failed to decode PKCS#12 clientCertificates[${index}] under Bun (openssl unavailable); supply PEM cert/key instead`
        )
      );
      return;
    }
    const outChunks: Buffer[] = [];
    let totalStdoutBytes = 0;
    let settled = false;
    const zeroOutChunks = () => {
      for (const c of outChunks) c.fill(0);
      outChunks.length = 0;
    };
    const timer = setTimeout(() => {
      try {
        child.kill('SIGKILL');
      } catch {
        // Ignore kill failures on already-exited child.
      }
      fail(
        `request.newContext: timed out decoding PKCS#12 clientCertificates[${index}] after ${PFX_DECODE_TIMEOUT_MS}ms`
      );
    }, PFX_DECODE_TIMEOUT_MS);
    const fail = (msg: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      zeroOutChunks();
      reject(new Error(msg));
    };
    child.stdout?.on('data', (c: Buffer) => {
      const buf = Buffer.isBuffer(c) ? c : Buffer.from(c);
      if (settled) {
        buf.fill(0);
        return;
      }
      totalStdoutBytes += buf.length;
      if (totalStdoutBytes > PFX_DECODE_MAX_STDOUT_BYTES) {
        buf.fill(0);
        try {
          child.kill('SIGKILL');
        } catch {
          // Ignore kill failures.
        }
        fail(
          `request.newContext: PKCS#12 clientCertificates[${index}] decoded output exceeded ${PFX_DECODE_MAX_STDOUT_BYTES} bytes`
        );
        return;
      }
      outChunks.push(buf);
    });
    child.stderr?.resume();
    child.once('error', () =>
      fail(
        `request.newContext: failed to decode PKCS#12 clientCertificates[${index}] under Bun (openssl unavailable); supply PEM cert/key instead`
      )
    );
    child.once('close', (code) => {
      clearTimeout(timer);
      if (settled) {
        zeroOutChunks();
        return;
      }
      if (code !== 0) {
        fail(
          `request.newContext: failed to decode PKCS#12 clientCertificates[${index}] (invalid PFX data or passphrase)`
        );
        return;
      }
      let combined: Buffer | null = null;
      try {
        combined = Buffer.concat(outChunks);
        zeroOutChunks();
        const pemText = combined.toString('utf8');
        const certs = pemText.match(/-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----/g);
        const keys = pemText.match(
          /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g
        );
        if (!certs || certs.length === 0 || !keys || keys.length === 0) {
          fail(
            `request.newContext: PKCS#12 clientCertificates[${index}] did not contain both a certificate and private key`
          );
          return;
        }
        const orderedCerts = orderCertChainForKey(certs, keys[0]);
        settled = true;
        resolve({
          cert: Buffer.from(orderedCerts.join('\n') + '\n', 'utf8'),
          key: Buffer.from(keys[0] + '\n', 'utf8'),
        });
      } finally {
        combined?.fill(0);
        zeroOutChunks();
      }
    });
    const passStream = child.stdio[3] as NodeJS.WritableStream | null | undefined;
    if (!passStream) {
      child.kill();
      fail(`request.newContext: failed to initialize passphrase pipe for clientCertificates[${index}]`);
      return;
    }
    passStream.on('error', () => {});
    child.stdin?.on('error', () => {});
    passStream.end(`${passphrase}\n`, 'utf8');
    child.stdin?.end(pfx);
  });
}

function findClientCertificate(
  certs: ResolvedClientCertificate[],
  targetUrl: URL
): ResolvedClientCertificate | undefined {
  if (targetUrl.protocol !== 'https:' || certs.length === 0) return undefined;
  return certs.find((c) => c.origin === targetUrl.origin);
}

function makeBasicAuthHeader(username: string, password: string): string {
  return `Basic ${Buffer.from(`${username}:${password}`, 'utf8').toString('base64')}`;
}

function escapeDigestQuoted(val: string): string {
  return val.replace(/\\/g, '\\\\').replace(/"/g, '\\"');
}

function parseDigestParams(paramStr: string): Record<string, string> {
  const params: Record<string, string> = {};
  let i = 0;
  const len = paramStr.length;
  while (i < len) {
    while (i < len && (paramStr[i] === ' ' || paramStr[i] === '\t' || paramStr[i] === ',')) i++;
    if (i >= len) break;
    const keyStart = i;
    while (i < len && paramStr[i] !== '=' && paramStr[i] !== ',' && paramStr[i] !== ' ') i++;
    const key = paramStr.slice(keyStart, i).trim().toLowerCase();
    while (i < len && paramStr[i] === ' ') i++;
    if (paramStr[i] !== '=') {
      // Hit next auth scheme token (e.g. "Basic realm=...") rather than key=value.
      break;
    }
    i++; // skip '='
    while (i < len && paramStr[i] === ' ') i++;
    let value = '';
    if (paramStr[i] === '"') {
      i++; // skip opening quote
      while (i < len && paramStr[i] !== '"') {
        if (paramStr[i] === '\\' && i + 1 < len) {
          value += paramStr[i + 1];
          i += 2;
        } else {
          value += paramStr[i++];
        }
      }
      if (paramStr[i] === '"') i++; // skip closing quote
    } else {
      const valStart = i;
      while (i < len && paramStr[i] !== ',' && paramStr[i] !== ' ' && paramStr[i] !== '\t') i++;
      value = paramStr.slice(valStart, i);
    }
    if (key) params[key] = value;
  }
  return params;
}

function computeDigestAuthHeader(
  challengeParams: Record<string, string>,
  creds: ResolvedHttpCredentials,
  method: string,
  targetUrl: URL,
  bodyBuf?: Buffer
): string | undefined {
  const realm = challengeParams.realm ?? '';
  const nonce = challengeParams.nonce;
  if (!nonce) return undefined;

  const rawAlg = (challengeParams.algorithm ?? 'MD5').toUpperCase();
  let hashAlg: string;
  let isSess = false;
  if (rawAlg === 'MD5') {
    hashAlg = 'md5';
  } else if (rawAlg === 'MD5-SESS') {
    hashAlg = 'md5';
    isSess = true;
  } else if (rawAlg === 'SHA-256' || rawAlg === 'SHA256') {
    hashAlg = 'sha256';
  } else if (rawAlg === 'SHA-256-SESS' || rawAlg === 'SHA256-SESS') {
    hashAlg = 'sha256';
    isSess = true;
  } else if (rawAlg === 'SHA-512-256' || rawAlg === 'SHA512-256') {
    hashAlg = 'sha512-256';
  } else if (rawAlg === 'SHA-512-256-SESS' || rawAlg === 'SHA512-256-SESS') {
    hashAlg = 'sha512-256';
    isSess = true;
  } else {
    return undefined;
  }

  let hashProbeOk = true;
  try {
    crypto.createHash(hashAlg);
  } catch {
    hashProbeOk = false;
  }
  if (!hashProbeOk) return undefined;

  const h = (data: string | Buffer): string =>
    crypto.createHash(hashAlg).update(data).digest('hex');

  const uri = `${targetUrl.pathname}${targetUrl.search}`;
  const cnonce = crypto.randomBytes(16).toString('hex');
  const nc = '00000001';

  let ha1 = h(`${creds.username}:${realm}:${creds.password}`);
  if (isSess) {
    ha1 = h(`${ha1}:${nonce}:${cnonce}`);
  }

  const qopList = challengeParams.qop
    ? challengeParams.qop
        .split(',')
        .map((q) => q.trim().toLowerCase())
        .filter(Boolean)
    : [];
  let selectedQop: 'auth' | 'auth-int' | undefined;
  if (qopList.includes('auth')) {
    selectedQop = 'auth';
  } else if (qopList.includes('auth-int')) {
    selectedQop = 'auth-int';
  } else if (qopList.length > 0) {
    return undefined;
  }

  const ha2 =
    selectedQop === 'auth-int'
      ? h(`${method}:${uri}:${h(bodyBuf ?? Buffer.alloc(0))}`)
      : h(`${method}:${uri}`);

  const response = selectedQop
    ? h(`${ha1}:${nonce}:${nc}:${cnonce}:${selectedQop}:${ha2}`)
    : h(`${ha1}:${nonce}:${ha2}`);

  const parts = [
    `username="${escapeDigestQuoted(creds.username)}"`,
    `realm="${escapeDigestQuoted(realm)}"`,
    `nonce="${escapeDigestQuoted(nonce)}"`,
    `uri="${escapeDigestQuoted(uri)}"`,
    `response="${response}"`,
  ];
  if (challengeParams.algorithm) {
    parts.push(`algorithm=${challengeParams.algorithm}`);
  }
  if (challengeParams.opaque !== undefined) {
    parts.push(`opaque="${escapeDigestQuoted(challengeParams.opaque)}"`);
  }
  if (selectedQop) {
    parts.push(`qop=${selectedQop}`);
    parts.push(`nc=${nc}`);
    parts.push(`cnonce="${cnonce}"`);
  } else if (isSess) {
    parts.push(`cnonce="${cnonce}"`);
  }
  return `Digest ${parts.join(', ')}`;
}

function findAuthChallengeOffset(wwwAuth: string, scheme: string, fromIndex = 0): number {
  const lower = wwwAuth.toLowerCase();
  const target = scheme.toLowerCase();
  let inQuotes = false;
  for (let i = fromIndex; i < lower.length; i++) {
    const ch = lower[i];
    if (inQuotes) {
      if (ch === '\\') {
        i++;
      } else if (ch === '"') {
        inQuotes = false;
      }
      continue;
    }
    if (ch === '"') {
      inQuotes = true;
      continue;
    }
    if (
      (i === 0 || lower[i - 1] === ',' || lower[i - 1] === ' ' || lower[i - 1] === '\t') &&
      lower.startsWith(target, i)
    ) {
      const after = i + target.length;
      if (
        after === lower.length ||
        lower[after] === ' ' ||
        lower[after] === '\t' ||
        lower[after] === ','
      ) {
        return after;
      }
    }
  }
  return -1;
}

function computeAuthHeaderForChallenge(
  wwwAuth: string | null,
  creds: ResolvedHttpCredentials,
  method: string,
  targetUrl: URL,
  bodyBuf: Buffer | undefined,
  skipBasic: boolean
): string | undefined {
  if (!wwwAuth) return undefined;
  let searchFrom = 0;
  while (true) {
    const digestOffset = findAuthChallengeOffset(wwwAuth, 'digest', searchFrom);
    if (digestOffset < 0) break;
    const params = parseDigestParams(wwwAuth.slice(digestOffset));
    const digestHeader = computeDigestAuthHeader(params, creds, method, targetUrl, bodyBuf);
    if (digestHeader) return digestHeader;
    searchFrom = digestOffset;
  }
  if (!skipBasic && findAuthChallengeOffset(wwwAuth, 'basic') >= 0) {
    return makeBasicAuthHeader(creds.username, creds.password);
  }
  return undefined;
}

function matchesCredentialOrigin(
  creds: ResolvedHttpCredentials,
  targetUrl: URL,
  crossedOrigin: boolean
): boolean {
  if (creds.origin) return targetUrl.origin === creds.origin;
  return !crossedOrigin;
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
  userAgent?: string;
  maxRedirects?: number;
  failOnStatusCode?: boolean;
  httpCredentials?: HttpCredentials | ResolvedHttpCredentials;
  proxy?: ProxySettings | ResolvedProxySettings;
  clientCertificates?: ResolvedClientCertificate[];
}

function isResolvedProxy(p: ProxySettings | ResolvedProxySettings): p is ResolvedProxySettings {
  return (p as ResolvedProxySettings)[RESOLVED_SYM] === true;
}

function isResolvedHttpCredentials(
  c: HttpCredentials | ResolvedHttpCredentials
): c is ResolvedHttpCredentials {
  return (c as ResolvedHttpCredentials)[RESOLVED_SYM] === true;
}

export class APIRequestContextImpl implements APIRequestContext {
  private baseURL?: string;
  private extraHeaders: Record<string, string>;
  private ignoreHTTPSErrors: boolean;
  private cookieStore: RequestCookieStore;
  private timeout: number;
  private userAgent?: string;
  private maxRedirects: number;
  private failOnStatusCode: boolean;
  private httpCredentials?: ResolvedHttpCredentials;
  private proxy?: ResolvedProxySettings;
  private clientCertificates: ResolvedClientCertificate[];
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
    this.userAgent =
      init.userAgent !== undefined
        ? assertNoHeaderControlChars(init.userAgent, 'userAgent')
        : undefined;
    this.maxRedirects =
      init.maxRedirects !== undefined ? validateMaxRedirects(init.maxRedirects) : 20;
    this.failOnStatusCode = !!init.failOnStatusCode;
    this.httpCredentials =
      init.httpCredentials === undefined
        ? undefined
        : isResolvedHttpCredentials(init.httpCredentials)
          ? init.httpCredentials
          : resolveHttpCredentials(init.httpCredentials);
    this.proxy =
      init.proxy === undefined
        ? undefined
        : isResolvedProxy(init.proxy)
          ? init.proxy
          : resolveProxySettings(init.proxy);
    this.clientCertificates = init.clientCertificates ? [...init.clientCertificates] : [];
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
    zeroResolvedClientCertificates(this.clientCertificates);
    this.clientCertificates = [];
    this.httpCredentials = undefined;
    this.proxy = undefined;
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
    // Merge order ensures explicit extraHTTPHeaders / per-request User-Agent overrides `userAgent`.
    const headers: Record<string, string> = {};
    const setHeader = (name: string, value: string) => {
      removeHeader(headers, name);
      headers[name] = value;
    };
    for (const source of [
      this.userAgent !== undefined ? { 'user-agent': this.userAgent } : {},
      this.extraHeaders,
      inherited.headers ?? {},
      options?.headers ?? {},
    ]) {
      for (const [k, v] of Object.entries(source)) setHeader(k, String(v));
    }
    const hasHeader = (name: string) => hasHeaderIn(headers, name);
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

    // Materialize body once before the hop loop so POST/PUT/PATCH retries (401) and 307/308
    // redirects replay cleanly without exhausting FormData streams.
    let payloadBuf: Buffer | undefined;
    if (body instanceof FormData) {
      const tmp = new globalThis.Response(body);
      const ct = tmp.headers.get('content-type');
      if (ct && !hasHeader('content-type')) {
        headers['content-type'] = ct;
      }
      payloadBuf = Buffer.from(await tmp.arrayBuffer());
    } else if (typeof body === 'string') {
      payloadBuf = Buffer.from(body, 'utf8');
    } else if (body instanceof Uint8Array) {
      payloadBuf = Buffer.from(body.buffer, body.byteOffset, body.byteLength);
    }

    const method = (options?.method ?? inherited.method ?? 'GET').toUpperCase();
    assertValidHttpMethod(method);
    for (const [k, v] of Object.entries(headers)) {
      assertValidHttpHeader(k, v);
    }
    // Redirects are followed here, one hop at a time, so that cookies set on the way are kept
    // and sent, as Playwright's request context does. `maxRedirects: 0` returns the 3xx
    // response itself; `N` follows at most N redirects and throws beyond (default 20).
    const limit =
      options?.maxRedirects !== undefined
        ? validateMaxRedirects(options.maxRedirects)
        : this.maxRedirects;
    const failOnStatusCode = options?.failOnStatusCode ?? this.failOnStatusCode;
    const timeout = options?.timeout ?? this.timeout;
    const signal = timeout > 0 ? AbortSignal.timeout(timeout) : undefined;
    let target = u.toString();
    let currentMethod = method;
    let currentPayload = payloadBuf;
    let crossedOrigin = false;
    let res: globalThis.Response;
    for (let hops = 0; ; hops++) {
      const targetUrl = new URL(target);
      assertValidHttpTargetUrl(targetUrl);
      const activeProxy =
        this.proxy && !shouldBypassProxy(targetUrl, this.proxy.bypass) ? this.proxy : undefined;
      const clientCert = findClientCertificate(this.clientCertificates, targetUrl);
      const needsNodeTransport = Boolean(
        activeProxy || clientCert || (this.ignoreHTTPSErrors && targetUrl.protocol === 'https:')
      );
      const sendBody =
        currentMethod === 'GET' || currentMethod === 'HEAD' ? undefined : currentPayload;

      let authHeaderForHop: string | undefined;
      let sentBasicProactively = false;
      if (
        this.httpCredentials &&
        this.httpCredentials.send === 'always' &&
        !hasHeaderIn(headers, 'authorization') &&
        matchesCredentialOrigin(this.httpCredentials, targetUrl, crossedOrigin)
      ) {
        authHeaderForHop = makeBasicAuthHeader(
          this.httpCredentials.username,
          this.httpCredentials.password
        );
        sentBasicProactively = true;
      }

      let authRetried = false;
      while (true) {
        const hopHeaders: Record<string, string> = { ...headers };
        const cookieHeader = await this.cookieStore.headerFor(target);
        if (cookieHeader && !hasHeaderIn(hopHeaders, 'cookie')) {
          hopHeaders.cookie = cookieHeader;
        }
        if (authHeaderForHop && !hasHeaderIn(hopHeaders, 'authorization')) {
          hopHeaders.authorization = authHeaderForHop;
        }
        try {
          if (needsNodeTransport) {
            res = await nodeTransportFetch({
              targetUrl,
              method: currentMethod,
              headers: hopHeaders,
              bodyBuf: sendBody,
              ignoreHTTPSErrors: this.ignoreHTTPSErrors,
              proxy: activeProxy,
              clientCert,
              signal,
            });
          } else {
            res = await globalThis.fetch(target, {
              redirect: 'manual',
              method: currentMethod,
              headers: hopHeaders,
              body: sendBody
                ? new Uint8Array(sendBody.buffer, sendBody.byteOffset, sendBody.byteLength)
                : undefined,
              signal,
            });
          }
        } catch (err) {
          if (signal?.aborted) throw new TimeoutError(`Request timed out after ${timeout}ms`);
          throw err;
        }
        await this.cookieStore.store(target, setCookieValues(res.headers));
        if (
          res.status === 401 &&
          !authRetried &&
          this.httpCredentials &&
          !hasHeaderIn(headers, 'authorization') &&
          matchesCredentialOrigin(this.httpCredentials, targetUrl, crossedOrigin)
        ) {
          const wwwAuth = res.headers.get('www-authenticate');
          const computed = computeAuthHeaderForChallenge(
            wwwAuth,
            this.httpCredentials,
            currentMethod,
            targetUrl,
            sendBody,
            sentBasicProactively
          );
          if (computed) {
            await res.body?.cancel();
            authHeaderForHop = computed;
            authRetried = true;
            continue;
          }
        }
        break;
      }

      const location = res.headers.get('location');
      if (limit === 0 || !REDIRECT_STATUSES.includes(res.status) || !location) break;
      if (hops >= limit) {
        await res.body?.cancel();
        throw new Error(`Max redirect count of ${limit} exceeded`);
      }
      await res.body?.cancel();
      const next = new URL(location, target);
      // The cookies of the next hop come from the jar; credentials and Host do not go to another origin.
      removeHeader(headers, 'cookie');
      if (next.origin !== targetUrl.origin) {
        removeHeader(headers, 'authorization');
        removeHeader(headers, 'proxy-authorization');
        removeHeader(headers, 'host');
        crossedOrigin = true;
      }
      target = next.toString();
      // As Playwright: 301/302 after a POST, and 303 after anything but GET/HEAD, continue as
      // GET without a body or its content headers.
      if (
        ((res.status === 301 || res.status === 302) && currentMethod === 'POST') ||
        (res.status === 303 && currentMethod !== 'GET' && currentMethod !== 'HEAD')
      ) {
        currentMethod = 'GET';
        currentPayload = undefined;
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
    if (failOnStatusCode && (status < 200 || status >= 400)) {
      let text = bodyBytes.toString('utf8');
      if (text.length > 1000) text = text.substring(0, 997) + '...';
      throw new Error(`${status} ${statusText}${text ? `\nResponse text:\n${text}` : ''}`);
    }
    return response;
  }
}

interface NodeTransportFetchParams {
  targetUrl: URL;
  method: string;
  headers: Record<string, string>;
  bodyBuf?: Buffer;
  ignoreHTTPSErrors: boolean;
  proxy?: ResolvedProxySettings;
  clientCert?: ResolvedClientCertificate;
  signal?: AbortSignal;
}

function buildTlsClientOptions(
  rawTargetHost: string,
  ignoreHTTPSErrors: boolean,
  clientCert?: ResolvedClientCertificate
): tls.ConnectionOptions {
  const servername = net.isIP(rawTargetHost) ? undefined : rawTargetHost;
  return {
    ...(servername ? { servername } : {}),
    rejectUnauthorized: !ignoreHTTPSErrors,
    ...(clientCert?.cert ? { cert: clientCert.cert } : {}),
    ...(clientCert?.key ? { key: clientCert.key } : {}),
    ...(clientCert?.pfx ? { pfx: clientCert.pfx } : {}),
    ...(clientCert?.passphrase !== undefined ? { passphrase: clientCert.passphrase } : {}),
  };
}

function createAbortError(signal?: AbortSignal): Error {
  const reason = signal?.reason;
  return reason instanceof Error ? reason : new Error('The operation was aborted');
}

const noopSocketError = () => {};

interface SocketHandoffGuard {
  err: Error | null;
  listener: (err: Error) => void;
}

const socketHandoffGuards = new WeakMap<net.Socket, SocketHandoffGuard>();

function attachSocketHandoffGuard(socket: net.Socket): void {
  if (socketHandoffGuards.has(socket)) return;
  const guard: SocketHandoffGuard = {
    err: null,
    listener: (err: Error) => {
      if (!guard.err) guard.err = err;
    },
  };
  socketHandoffGuards.set(socket, guard);
  socket.on('error', guard.listener);
}

function consumeSocketHandoffGuard(socket: net.Socket): Error | null {
  const guard = socketHandoffGuards.get(socket);
  if (!guard) return null;
  socketHandoffGuards.delete(socket);
  socket.removeListener('error', guard.listener);
  return guard.err;
}

function destroySocketSafely(socket: net.Socket): void {
  socket.on('error', noopSocketError);
  consumeSocketHandoffGuard(socket);
  socket.destroy();
}

function connectTcpSocket(
  host: string,
  port: number,
  signal?: AbortSignal
): Promise<net.Socket> {
  return new Promise<net.Socket>((resolve, reject) => {
    if (signal?.aborted) {
      reject(createAbortError(signal));
      return;
    }
    const socket = net.connect({ host, port });
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      socket.on('error', noopSocketError);
      cleanup();
      socket.destroy();
      reject(createAbortError(signal));
    };
    const cleanup = () => {
      signal?.removeEventListener('abort', onAbort);
      socket.removeListener('error', onError);
      socket.removeListener('connect', onConnect);
    };
    const onError = (err: Error) => {
      if (settled) return;
      settled = true;
      socket.on('error', noopSocketError);
      cleanup();
      socket.destroy();
      reject(err);
    };
    const onConnect = () => {
      if (settled) return;
      settled = true;
      attachSocketHandoffGuard(socket);
      cleanup();
      resolve(socket);
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    socket.on('error', onError);
    socket.once('connect', onConnect);
  });
}

function upgradeToTls(
  socket: net.Socket,
  tlsOpts: tls.ConnectionOptions,
  signal?: AbortSignal
): Promise<tls.TLSSocket> {
  return new Promise<tls.TLSSocket>((resolve, reject) => {
    const priorErr = consumeSocketHandoffGuard(socket);
    if (priorErr) {
      destroySocketSafely(socket);
      reject(priorErr);
      return;
    }
    if (signal?.aborted) {
      destroySocketSafely(socket);
      reject(createAbortError(signal));
      return;
    }
    // Keep underlying socket protected against late/raw errors while TLS owns it.
    socket.on('error', noopSocketError);
    const tlsSocket = tls.connect({ ...tlsOpts, socket });
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      tlsSocket.on('error', noopSocketError);
      cleanup();
      tlsSocket.destroy();
      socket.destroy();
      reject(createAbortError(signal));
    };
    const cleanup = () => {
      signal?.removeEventListener('abort', onAbort);
      tlsSocket.removeListener('error', onError);
      tlsSocket.removeListener('secureConnect', onSecureConnect);
    };
    const onError = (err: Error) => {
      if (settled) return;
      settled = true;
      tlsSocket.on('error', noopSocketError);
      cleanup();
      tlsSocket.destroy();
      socket.destroy();
      reject(err);
    };
    const onSecureConnect = () => {
      if (settled) return;
      settled = true;
      attachSocketHandoffGuard(tlsSocket);
      cleanup();
      resolve(tlsSocket);
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    tlsSocket.on('error', onError);
    tlsSocket.once('secureConnect', onSecureConnect);
  });
}

function connectTlsSocket(
  host: string,
  port: number,
  tlsOpts: tls.ConnectionOptions,
  signal?: AbortSignal
): Promise<tls.TLSSocket> {
  return new Promise<tls.TLSSocket>((resolve, reject) => {
    if (signal?.aborted) {
      reject(createAbortError(signal));
      return;
    }
    const tlsSocket = tls.connect({ ...tlsOpts, host, port });
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      tlsSocket.on('error', noopSocketError);
      cleanup();
      tlsSocket.destroy();
      reject(createAbortError(signal));
    };
    const cleanup = () => {
      signal?.removeEventListener('abort', onAbort);
      tlsSocket.removeListener('error', onError);
      tlsSocket.removeListener('secureConnect', onSecureConnect);
    };
    const onError = (err: Error) => {
      if (settled) return;
      settled = true;
      tlsSocket.on('error', noopSocketError);
      cleanup();
      tlsSocket.destroy();
      reject(err);
    };
    const onSecureConnect = () => {
      if (settled) return;
      settled = true;
      attachSocketHandoffGuard(tlsSocket);
      cleanup();
      resolve(tlsSocket);
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    tlsSocket.on('error', onError);
    tlsSocket.once('secureConnect', onSecureConnect);
  });
}

class SocketByteReader {
  private readonly socket: net.Socket;
  private readonly signal?: AbortSignal;
  private chunks: Buffer[] = [];
  private headIdx = 0;
  private headOffset = 0;
  private bufferedBytes = 0;
  private pendingResolve: (() => void) | null = null;
  private pendingReject: ((err: Error) => void) | null = null;
  private ended = false;
  private closedErr: Error | null = null;
  private detached = false;

  private readonly onData = (chunk: Buffer) => {
    const b = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    if (b.length > 0) {
      this.chunks.push(b);
      this.bufferedBytes += b.length;
    }
    this.wake();
  };
  private readonly onEnd = () => {
    this.ended = true;
    this.wake();
  };
  private readonly onError = (err: Error) => {
    if (!this.closedErr) this.closedErr = err;
    this.fail(err);
  };
  private readonly onClose = () => {
    this.ended = true;
    this.wake();
  };
  private readonly onAbort = () => {
    const err = createAbortError(this.signal);
    if (!this.closedErr) this.closedErr = err;
    this.socket.destroy();
    this.fail(err);
  };

  constructor(socket: net.Socket, signal?: AbortSignal) {
    this.socket = socket;
    this.signal = signal;
    socket.on('error', this.onError);
    const priorErr = consumeSocketHandoffGuard(socket);
    if (priorErr) {
      this.closedErr = priorErr;
    }
    socket.on('data', this.onData);
    socket.once('end', this.onEnd);
    socket.once('close', this.onClose);
    socket.resume();
    signal?.addEventListener('abort', this.onAbort, { once: true });
    if (signal?.aborted) {
      this.onAbort();
    }
  }

  private advanceHead(): void {
    this.headIdx++;
    this.headOffset = 0;
    if (this.headIdx >= this.chunks.length) {
      this.chunks.length = 0;
      this.headIdx = 0;
    } else if (this.headIdx >= 64 && this.headIdx * 2 >= this.chunks.length) {
      this.chunks = this.chunks.slice(this.headIdx);
      this.headIdx = 0;
    }
  }

  private consumeBytes(n: number): Buffer {
    if (n === 0) return Buffer.alloc(0);
    const first = this.chunks[this.headIdx];
    const firstAvail = first.length - this.headOffset;
    if (n <= firstAvail) {
      const out = first.subarray(this.headOffset, this.headOffset + n);
      this.headOffset += n;
      this.bufferedBytes -= n;
      if (this.headOffset === first.length) {
        this.advanceHead();
      }
      return out;
    }
    const out = Buffer.allocUnsafe(n);
    let written = 0;
    while (written < n) {
      const cur = this.chunks[this.headIdx];
      const avail = cur.length - this.headOffset;
      const take = Math.min(avail, n - written);
      cur.copy(out, written, this.headOffset, this.headOffset + take);
      written += take;
      this.headOffset += take;
      this.bufferedBytes -= take;
      if (this.headOffset === cur.length) {
        this.advanceHead();
      }
    }
    return out;
  }

  private drainAll(): Buffer {
    if (this.bufferedBytes === 0) return Buffer.alloc(0);
    return this.consumeBytes(this.bufferedBytes);
  }

  private byteAt(chunkIndex: number, offset: number): number | undefined {
    let ci = chunkIndex;
    let off = offset;
    while (ci < this.chunks.length) {
      const c = this.chunks[ci];
      if (off < c.length) return c[off];
      off -= c.length;
      ci++;
    }
    return undefined;
  }

  private indexOfDelimiter(delimiter: Buffer, fromLogicalOffset: number): number {
    const dLen = delimiter.length;
    if (dLen === 0) return fromLogicalOffset;
    if (this.bufferedBytes - fromLogicalOffset < dLen) return -1;

    let logicalBase = 0;
    for (let ci = this.headIdx; ci < this.chunks.length; ci++) {
      const chunk = this.chunks[ci];
      const chunkStart = ci === this.headIdx ? this.headOffset : 0;
      const chunkAvail = chunk.length - chunkStart;
      const chunkEndLogical = logicalBase + chunkAvail;

      if (chunkEndLogical > fromLogicalOffset) {
        const localStart =
          fromLogicalOffset > logicalBase
            ? chunkStart + (fromLogicalOffset - logicalBase)
            : chunkStart;

        // Fast intra-chunk scan when the entire delimiter fits inside this chunk.
        if (chunk.length - localStart >= dLen) {
          const hit = chunk.indexOf(delimiter, localStart);
          if (hit >= 0) {
            return logicalBase + (hit - chunkStart);
          }
        }

        // Cross-boundary scan for the last (dLen - 1) start positions of this chunk.
        const boundaryStart = Math.max(localStart, chunk.length - (dLen - 1));
        for (let pos = boundaryStart; pos < chunk.length; pos++) {
          if (chunk[pos] !== delimiter[0]) continue;
          let matched = true;
          for (let j = 1; j < dLen; j++) {
            const b = this.byteAt(ci, pos + j);
            if (b !== delimiter[j]) {
              matched = false;
              break;
            }
          }
          if (matched) {
            return logicalBase + (pos - chunkStart);
          }
        }
      }
      logicalBase = chunkEndLogical;
    }
    return -1;
  }

  private wake(): void {
    if (this.pendingResolve) {
      const r = this.pendingResolve;
      this.pendingResolve = null;
      this.pendingReject = null;
      r();
    }
  }

  private fail(err: Error): void {
    if (this.pendingReject) {
      const r = this.pendingReject;
      this.pendingResolve = null;
      this.pendingReject = null;
      r(err);
    }
  }

  private async waitMore(): Promise<void> {
    if (this.signal?.aborted) throw createAbortError(this.signal);
    if (this.closedErr) throw this.closedErr;
    if (this.ended) return;
    await new Promise<void>((resolve, reject) => {
      this.pendingResolve = resolve;
      this.pendingReject = reject;
    });
  }

  async readExact(
    n: number,
    eofMessage = 'Unexpected EOF while reading from socket',
    maxBytes: number = MAX_HTTP_BODY_BYTES
  ): Promise<Buffer> {
    if (n > maxBytes) {
      throw new Error(`HTTP response body exceeded maximum size of ${maxBytes} bytes`);
    }
    while (this.bufferedBytes < n) {
      if (this.signal?.aborted) throw createAbortError(this.signal);
      if (this.closedErr) throw this.closedErr;
      if (this.ended) throw new Error(eofMessage);
      await this.waitMore();
    }
    return this.consumeBytes(n);
  }

  async readUntil(delimiter: Buffer, maxBytes: number, eofMessage: string): Promise<Buffer> {
    let searchFrom = 0;
    const overlap = Math.max(0, delimiter.length - 1);
    while (true) {
      const idx = this.indexOfDelimiter(delimiter, searchFrom);
      if (idx >= 0) {
        if (idx > maxBytes) {
          throw new Error(`HTTP header block exceeded maximum size of ${maxBytes} bytes`);
        }
        const out = this.consumeBytes(idx);
        this.consumeBytes(delimiter.length);
        return out;
      }
      if (this.bufferedBytes > maxBytes + overlap) {
        throw new Error(`HTTP header block exceeded maximum size of ${maxBytes} bytes`);
      }
      searchFrom = Math.max(0, this.bufferedBytes - overlap);
      if (this.signal?.aborted) throw createAbortError(this.signal);
      if (this.closedErr) throw this.closedErr;
      if (this.ended) throw new Error(eofMessage);
      await this.waitMore();
    }
  }

  async readToEof(maxBytes: number = MAX_HTTP_BODY_BYTES): Promise<Buffer> {
    while (!this.ended) {
      if (this.bufferedBytes > maxBytes) {
        throw new Error(`HTTP response body exceeded maximum size of ${maxBytes} bytes`);
      }
      if (this.signal?.aborted) throw createAbortError(this.signal);
      if (this.closedErr) throw this.closedErr;
      await this.waitMore();
    }
    if (this.bufferedBytes > maxBytes) {
      throw new Error(`HTTP response body exceeded maximum size of ${maxBytes} bytes`);
    }
    if (this.signal?.aborted) throw createAbortError(this.signal);
    if (this.closedErr) throw this.closedErr;
    return this.drainAll();
  }

  detach(preserveBuffered: boolean): void {
    if (this.detached) return;
    this.detached = true;
    if (preserveBuffered) {
      attachSocketHandoffGuard(this.socket);
    } else {
      this.socket.on('error', noopSocketError);
    }
    this.socket.removeListener('data', this.onData);
    this.socket.removeListener('end', this.onEnd);
    this.socket.removeListener('error', this.onError);
    this.socket.removeListener('close', this.onClose);
    this.signal?.removeEventListener('abort', this.onAbort);
    if (preserveBuffered) {
      this.socket.pause();
      const remaining = this.drainAll();
      if (remaining.length > 0) {
        this.socket.unshift(remaining);
      }
    } else {
      this.chunks.length = 0;
      this.headIdx = 0;
      this.headOffset = 0;
      this.bufferedBytes = 0;
    }
  }
}

const CRLF = Buffer.from('\r\n');
const CRLF_CRLF = Buffer.from('\r\n\r\n');

async function openHttpConnectTunnel(
  proxy: ResolvedProxySettings,
  targetUrl: URL,
  ignoreHTTPSErrors: boolean,
  signal?: AbortSignal
): Promise<net.Socket> {
  const targetPort = assertValidHttpTargetUrl(targetUrl);
  const connectAuthority = `${formatHostForAuthority(targetUrl.hostname)}:${targetPort}`;
  if (INVALID_REQUEST_TARGET_RE.test(connectAuthority)) {
    throw new Error('Invalid proxy CONNECT authority');
  }
  const socket: net.Socket =
    proxy.protocol === 'https:'
      ? await connectTlsSocket(
          proxy.host,
          proxy.port,
          {
            ...(proxy.servername ? { servername: proxy.servername } : {}),
            rejectUnauthorized: !ignoreHTTPSErrors,
          },
          signal
        )
      : await connectTcpSocket(proxy.host, proxy.port, signal);

  const reader = new SocketByteReader(socket, signal);
  try {
    let reqHead = `CONNECT ${connectAuthority} HTTP/1.1\r\nHost: ${connectAuthority}\r\n`;
    if (proxy.username !== undefined || proxy.password !== undefined) {
      reqHead += `Proxy-Authorization: ${makeBasicAuthHeader(proxy.username ?? '', proxy.password ?? '')}\r\n`;
    }
    reqHead += '\r\n';
    socket.write(reqHead, 'latin1');

    const headBuf = await reader.readUntil(
      CRLF_CRLF,
      MAX_HTTP_HEADER_BYTES,
      'Proxy closed connection before completing CONNECT response'
    );
    const firstLine = headBuf.toString('latin1').split('\r\n')[0] ?? '';
    const match = /^HTTP\/\d+\.\d+\s+(\d{3})(?:\s+(.*))?$/.exec(firstLine);
    if (!match) {
      throw new Error(`Invalid proxy CONNECT response: ${firstLine}`);
    }
    const statusCode = Number(match[1]);
    const statusMessage = (match[2] ?? '').trim();
    if (statusCode !== 200) {
      throw new Error(
        `Proxy CONNECT failed with status ${statusCode}${statusMessage ? ` ${statusMessage}` : ''}`
      );
    }
    reader.detach(true);
    return socket;
  } catch (err) {
    reader.detach(false);
    destroySocketSafely(socket);
    throw err;
  }
}

async function openSocks5Tunnel(
  proxy: ResolvedProxySettings,
  targetHost: string,
  targetPort: number,
  signal?: AbortSignal
): Promise<net.Socket> {
  const socket = await connectTcpSocket(proxy.host, proxy.port, signal);
  const reader = new SocketByteReader(socket, signal);
  const eofMsg = 'SOCKS5 proxy closed connection unexpectedly';
  try {
    const hasAuth = proxy.username !== undefined || proxy.password !== undefined;
    // RFC 1928 greeting
    socket.write(hasAuth ? Buffer.from([0x05, 0x02, 0x00, 0x02]) : Buffer.from([0x05, 0x01, 0x00]));
    const greetResp = await reader.readExact(2, eofMsg);
    if (greetResp[0] !== 0x05) {
      throw new Error(`Invalid SOCKS5 proxy version response: 0x${greetResp[0].toString(16)}`);
    }
    const selectedMethod = greetResp[1];
    if (selectedMethod === 0xff) {
      throw new Error('SOCKS5 proxy rejected all authentication methods');
    }
    if (selectedMethod === 0x02) {
      if (!hasAuth) {
        throw new Error('SOCKS5 proxy requires username/password authentication');
      }
      const userBuf = Buffer.from(proxy.username ?? '', 'utf8');
      const passBuf = Buffer.from(proxy.password ?? '', 'utf8');
      // RFC 1929 subnegotiation
      socket.write(
        Buffer.concat([
          Buffer.from([0x01, userBuf.length]),
          userBuf,
          Buffer.from([passBuf.length]),
          passBuf,
        ])
      );
      const authResp = await reader.readExact(2, eofMsg);
      if (authResp[0] !== 0x01 || authResp[1] !== 0x00) {
        throw new Error(`SOCKS5 authentication failed with status 0x${authResp[1].toString(16)}`);
      }
    } else if (selectedMethod !== 0x00) {
      throw new Error(`Unsupported SOCKS5 authentication method 0x${selectedMethod.toString(16)}`);
    }

    // RFC 1928 CONNECT request using ATYP=0x03 (domain name) to prevent local DNS leakage.
    const hostBuf = Buffer.from(targetHost, 'utf8');
    if (hostBuf.length === 0 || hostBuf.length > 255) {
      throw new Error(`SOCKS5 target hostname length invalid (${hostBuf.length} bytes)`);
    }
    const portBuf = Buffer.alloc(2);
    portBuf.writeUInt16BE(targetPort, 0);
    socket.write(
      Buffer.concat([Buffer.from([0x05, 0x01, 0x00, 0x03, hostBuf.length]), hostBuf, portBuf])
    );

    const replyHdr = await reader.readExact(4, eofMsg);
    if (replyHdr[0] !== 0x05) {
      throw new Error(`Invalid SOCKS5 CONNECT reply version: 0x${replyHdr[0].toString(16)}`);
    }
    if (replyHdr[1] !== 0x00) {
      throw new Error(`SOCKS5 CONNECT failed with reply code 0x${replyHdr[1].toString(16)}`);
    }
    const atyp = replyHdr[3];
    if (atyp === 0x01) {
      await reader.readExact(4 + 2, eofMsg);
    } else if (atyp === 0x03) {
      const lenBuf = await reader.readExact(1, eofMsg);
      await reader.readExact(lenBuf[0] + 2, eofMsg);
    } else if (atyp === 0x04) {
      await reader.readExact(16 + 2, eofMsg);
    } else {
      throw new Error(`Invalid SOCKS5 reply ATYP: 0x${atyp.toString(16)}`);
    }

    reader.detach(true);
    return socket;
  } catch (err) {
    reader.detach(false);
    destroySocketSafely(socket);
    throw err;
  }
}

async function readChunkedBody(
  reader: SocketByteReader,
  maxBytes: number = MAX_HTTP_BODY_BYTES
): Promise<Buffer> {
  const chunks: Buffer[] = [];
  let totalBodyBytes = 0;
  while (true) {
    const sizeLineBuf = await reader.readUntil(
      CRLF,
      8192,
      'Unexpected EOF while reading chunked HTTP response'
    );
    const sizeToken = sizeLineBuf.toString('latin1').split(';')[0].trim();
    if (!/^[0-9a-fA-F]+$/.test(sizeToken)) {
      throw new Error(`Invalid HTTP chunk size: ${JSON.stringify(sizeToken)}`);
    }
    const size = Number.parseInt(sizeToken, 16);
    if (!Number.isSafeInteger(size) || size < 0) {
      throw new Error(`Invalid HTTP chunk size: ${JSON.stringify(sizeToken)}`);
    }
    if (size === 0) {
      // Consume trailing headers until empty line, capping total trailer bytes.
      let totalTrailerBytes = 0;
      while (true) {
        const remaining = MAX_HTTP_HEADER_BYTES - totalTrailerBytes;
        const trailer = await reader.readUntil(
          CRLF,
          remaining,
          'Unexpected EOF in chunked HTTP trailers'
        );
        if (trailer.length === 0) break;
        totalTrailerBytes += trailer.length + 2;
        if (totalTrailerBytes > MAX_HTTP_HEADER_BYTES) {
          throw new Error(
            `HTTP chunked trailers exceeded maximum size of ${MAX_HTTP_HEADER_BYTES} bytes`
          );
        }
      }
      return Buffer.concat(chunks);
    }
    if (size > maxBytes - totalBodyBytes) {
      throw new Error(`HTTP response body exceeded maximum size of ${maxBytes} bytes`);
    }
    totalBodyBytes += size;
    const data = await reader.readExact(size, 'Unexpected EOF inside HTTP chunk payload', maxBytes);
    chunks.push(data);
    const sep = await reader.readExact(2, 'Unexpected EOF after HTTP chunk payload');
    if (sep[0] !== 0x0d || sep[1] !== 0x0a) {
      throw new Error('Malformed HTTP chunk terminator');
    }
  }
}

function decompressResponseBody(
  raw: Buffer,
  contentEncoding: string | null,
  maxOutputLength: number = MAX_HTTP_BODY_BYTES
): Buffer {
  if (!contentEncoding || raw.length === 0) return raw;
  let out = raw;
  const encodings = contentEncoding
    .split(',')
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean)
    .reverse();
  if (encodings.length > MAX_CONTENT_ENCODINGS) {
    throw new Error(
      `HTTP response Content-Encoding chain exceeds maximum of ${MAX_CONTENT_ENCODINGS} encodings`
    );
  }
  const zlibOpts = { maxOutputLength };
  for (const enc of encodings) {
    if (enc === 'gzip' || enc === 'x-gzip') {
      out = zlib.gunzipSync(out, zlibOpts);
    } else if (enc === 'deflate') {
      try {
        out = zlib.inflateSync(out, zlibOpts);
      } catch (err) {
        if (
          err instanceof RangeError ||
          (err as NodeJS.ErrnoException)?.code === 'ERR_BUFFER_TOO_LARGE'
        ) {
          throw err;
        }
        out = zlib.inflateRawSync(out, zlibOpts);
      }
    } else if (enc === 'br') {
      out = zlib.brotliDecompressSync(out, zlibOpts);
    } else if (enc === 'identity') {
      // no-op
    }
    if (out.length > maxOutputLength) {
      throw new Error(
        `Decompressed HTTP response body exceeded maximum size of ${maxOutputLength} bytes`
      );
    }
  }
  return out;
}

async function sendHttp1OverSocket(
  socket: net.Socket,
  requestTarget: string,
  method: string,
  headers: Record<string, string>,
  bodyBuf: Buffer | undefined,
  signal?: AbortSignal
): Promise<globalThis.Response> {
  const reader = new SocketByteReader(socket, signal);
  try {
    assertValidHttpMethod(method);
    if (!requestTarget || INVALID_REQUEST_TARGET_RE.test(requestTarget)) {
      throw new Error('Invalid HTTP request target characters');
    }
    let reqHead = `${method} ${requestTarget} HTTP/1.1\r\n`;
    for (const [k, v] of Object.entries(headers)) {
      assertValidHttpHeader(k, v);
      reqHead += `${k}: ${v}\r\n`;
    }
    reqHead += '\r\n';
    socket.write(reqHead, 'latin1');
    if (bodyBuf && bodyBuf.length > 0) {
      socket.write(bodyBuf);
    }

    // Read response headers, skipping any interim 1xx status blocks (e.g., 100 Continue).
    let status = 200;
    let statusText = '';
    let hdrs = new Headers();
    let interimCount = 0;
    while (true) {
      const headBuf = await reader.readUntil(
        CRLF_CRLF,
        MAX_HTTP_HEADER_BYTES,
        'Socket closed before HTTP response headers were received'
      );
      const lines = headBuf.toString('latin1').split('\r\n');
      const statusLine = lines[0] ?? '';
      const m = /^HTTP\/\d+\.\d+\s+(\d{3})(?:\s+(.*))?$/.exec(statusLine);
      if (!m) {
        throw new Error(`Invalid HTTP response status line: ${statusLine}`);
      }
      status = Number(m[1]);
      statusText = (m[2] ?? '').trim();
      hdrs = new Headers();
      for (let i = 1; i < lines.length; i++) {
        const line = lines[i];
        const colon = line.indexOf(':');
        if (colon <= 0) continue;
        const name = line.slice(0, colon).trim();
        const val = line.slice(colon + 1).trim();
        hdrs.append(name, val);
      }
      if (status === 101) {
        throw new Error('HTTP 101 Switching Protocols is not supported by APIRequestContext');
      }
      if (status >= 100 && status < 200) {
        interimCount++;
        if (interimCount > MAX_INTERIM_RESPONSES) {
          throw new Error(
            `Exceeded maximum of ${MAX_INTERIM_RESPONSES} interim 1xx HTTP responses`
          );
        }
        continue;
      }
      break;
    }

    // 204/205/304 and HEAD responses carry no message body.
    if (status === 204 || status === 205 || status === 304 || method === 'HEAD') {
      return new globalThis.Response(null, { status, statusText, headers: hdrs });
    }

    const teHeader = hdrs.get('transfer-encoding');
    const clHeader = hdrs.get('content-length');
    if (teHeader !== null && clHeader !== null) {
      throw new Error(
        'HTTP response must not contain both Transfer-Encoding and Content-Length headers'
      );
    }

    let raw: Buffer;
    if (teHeader !== null) {
      const teTokens = teHeader
        .split(',')
        .map((t) => t.trim().toLowerCase())
        .filter(Boolean);
      if (
        teTokens.length === 0 ||
        teTokens[teTokens.length - 1] !== 'chunked' ||
        teTokens.indexOf('chunked') !== teTokens.length - 1 ||
        teTokens.some((tok) => !HTTP_TOKEN_RE.test(tok))
      ) {
        throw new Error(`Invalid Transfer-Encoding header: ${teHeader}`);
      }
      raw = await readChunkedBody(reader, MAX_HTTP_BODY_BYTES);
    } else if (clHeader !== null) {
      const rawParts = clHeader.split(',').map((p) => p.trim());
      if (rawParts.length === 0 || rawParts.some((p) => !/^\d+$/.test(p))) {
        throw new Error(`Invalid Content-Length header: ${clHeader}`);
      }
      const parsedLengths = rawParts.map((p) => Number(p));
      if (
        parsedLengths.some((v) => !Number.isSafeInteger(v) || v < 0) ||
        new Set(rawParts).size !== 1
      ) {
        throw new Error(`Invalid Content-Length header: ${clHeader}`);
      }
      const cl = parsedLengths[0];
      if (cl > MAX_HTTP_BODY_BYTES) {
        throw new Error(`HTTP response body exceeded maximum size of ${MAX_HTTP_BODY_BYTES} bytes`);
      }
      raw =
        cl === 0
          ? Buffer.alloc(0)
          : await reader.readExact(cl, 'Truncated HTTP response body', MAX_HTTP_BODY_BYTES);
    } else {
      raw = await reader.readToEof(MAX_HTTP_BODY_BYTES);
    }

    raw = decompressResponseBody(raw, hdrs.get('content-encoding'), MAX_HTTP_BODY_BYTES);
    return new globalThis.Response(new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength), {
      status,
      statusText,
      headers: hdrs,
    });
  } finally {
    reader.detach(false);
    destroySocketSafely(socket);
  }
}

async function nodeTransportFetch(params: NodeTransportFetchParams): Promise<globalThis.Response> {
  const { targetUrl, method, headers, bodyBuf, ignoreHTTPSErrors, proxy, clientCert, signal } =
    params;
  const targetPort = assertValidHttpTargetUrl(targetUrl);
  const rawTargetHost = stripIpv6Brackets(targetUrl.hostname);
  const originHeaders: Record<string, string> = { ...headers };
  // Never forward Proxy-Authorization to origin servers or bypassed direct requests.
  removeHeader(originHeaders, 'proxy-authorization');
  // Strip caller-supplied framing and connection headers to prevent CL/TE smuggling or keep-alive stalls.
  removeHeader(originHeaders, 'content-length');
  removeHeader(originHeaders, 'transfer-encoding');
  removeHeader(originHeaders, 'connection');
  if (!hasHeaderIn(originHeaders, 'host')) {
    originHeaders.host = targetUrl.host;
  }
  originHeaders.connection = 'close';
  if (bodyBuf !== undefined) {
    originHeaders['content-length'] = String(bodyBuf.length);
  } else if (method === 'POST' || method === 'PUT' || method === 'PATCH') {
    originHeaders['content-length'] = '0';
  }
  const requestPath = `${targetUrl.pathname}${targetUrl.search}`;

  // Case 1: Direct request (no proxy or proxy bypassed).
  if (!proxy) {
    if (targetUrl.protocol === 'https:') {
      const tlsOpts = buildTlsClientOptions(rawTargetHost, ignoreHTTPSErrors, clientCert);
      const tlsSocket = await connectTlsSocket(rawTargetHost, targetPort, tlsOpts, signal);
      return sendHttp1OverSocket(tlsSocket, requestPath, method, originHeaders, bodyBuf, signal);
    }
    const tcpSocket = await connectTcpSocket(rawTargetHost, targetPort, signal);
    return sendHttp1OverSocket(tcpSocket, requestPath, method, originHeaders, bodyBuf, signal);
  }

  // Case 2: SOCKS5 proxy (HTTP or HTTPS target).
  if (proxy.protocol === 'socks5:') {
    const tcpSocket = await openSocks5Tunnel(proxy, rawTargetHost, targetPort, signal);
    if (targetUrl.protocol === 'https:') {
      const tlsOpts = buildTlsClientOptions(rawTargetHost, ignoreHTTPSErrors, clientCert);
      const tlsSocket = await upgradeToTls(tcpSocket, tlsOpts, signal);
      return sendHttp1OverSocket(tlsSocket, requestPath, method, originHeaders, bodyBuf, signal);
    }
    return sendHttp1OverSocket(tcpSocket, requestPath, method, originHeaders, bodyBuf, signal);
  }

  // Case 3: HTTP target over HTTP/HTTPS forward proxy (absolute-form URI + Proxy-Authorization).
  if (targetUrl.protocol === 'http:') {
    const absoluteFormUri = `${targetUrl.origin}${targetUrl.pathname}${targetUrl.search}`;
    const proxyReqHeaders: Record<string, string> = { ...originHeaders };
    if (proxy.username !== undefined || proxy.password !== undefined) {
      proxyReqHeaders['proxy-authorization'] = makeBasicAuthHeader(
        proxy.username ?? '',
        proxy.password ?? ''
      );
    }
    const proxySocket: net.Socket =
      proxy.protocol === 'https:'
        ? await connectTlsSocket(
            proxy.host,
            proxy.port,
            {
              ...(proxy.servername ? { servername: proxy.servername } : {}),
              rejectUnauthorized: !ignoreHTTPSErrors,
            },
            signal
          )
        : await connectTcpSocket(proxy.host, proxy.port, signal);
    return sendHttp1OverSocket(
      proxySocket,
      absoluteFormUri,
      method,
      proxyReqHeaders,
      bodyBuf,
      signal
    );
  }

  // Case 4: HTTPS target over HTTP/HTTPS proxy (CONNECT tunnel + TLS + origin request without Proxy-Authorization).
  const tunnelSocket = await openHttpConnectTunnel(proxy, targetUrl, ignoreHTTPSErrors, signal);
  const tlsOpts = buildTlsClientOptions(rawTargetHost, ignoreHTTPSErrors, clientCert);
  const tlsSocket = await upgradeToTls(tunnelSocket, tlsOpts, signal);
  return sendHttp1OverSocket(tlsSocket, requestPath, method, originHeaders, bodyBuf, signal);
}

instrumentApi(APIRequestContextImpl.prototype, 'apiRequestContext');

/**
 * Shared async builder used by `createStandaloneRequestContext`, `worker.ts`, and `browser.ts`
 * (`context.request`) so every `APIRequestContext` validates and inherits the exact same options.
 */
export async function buildRequestContextInit(
  options: APIRequestNewContextOptions = {},
  inheritedUse: PlayRightUseOptions = {},
  configDir: string = process.cwd(),
  cookies?: RequestCookieStore
): Promise<APIRequestContextInit> {
  const baseURL = 'baseURL' in options ? options.baseURL : inheritedUse.baseURL;
  const extraHTTPHeaders =
    'extraHTTPHeaders' in options ? options.extraHTTPHeaders : inheritedUse.extraHTTPHeaders;
  const ignoreHTTPSErrors =
    'ignoreHTTPSErrors' in options ? options.ignoreHTTPSErrors : inheritedUse.ignoreHTTPSErrors;
  const storageState =
    'storageState' in options ? options.storageState : inheritedUse.storageState;
  const rawUserAgent = 'userAgent' in options ? options.userAgent : inheritedUse.userAgent;
  const rawHttpCredentials =
    'httpCredentials' in options ? options.httpCredentials : inheritedUse.httpCredentials;
  const rawProxy = 'proxy' in options ? options.proxy : inheritedUse.proxy;
  const rawClientCertificates =
    'clientCertificates' in options
      ? options.clientCertificates
      : inheritedUse.clientCertificates;

  const userAgent =
    rawUserAgent !== undefined
      ? assertNoHeaderControlChars(rawUserAgent, 'userAgent')
      : undefined;
  const maxRedirects =
    options.maxRedirects !== undefined ? validateMaxRedirects(options.maxRedirects) : 20;
  const failOnStatusCode = Boolean(options.failOnStatusCode);
  const httpCredentials = resolveHttpCredentials(rawHttpCredentials);
  const proxy = resolveProxySettings(rawProxy);

  // Resolve storageState before clientCertificates so any file/JSON error occurs before secret buffers are allocated.
  let cookieStore = cookies;
  if (!cookieStore) {
    const jar = new CookieJar();
    if (storageState !== undefined && storageState !== null) {
      let state: StorageState | undefined;
      if (typeof storageState === 'string') {
        const raw = await fs.readFile(path.resolve(configDir, storageState), 'utf8');
        state = JSON.parse(raw) as StorageState;
      } else {
        state = storageState;
      }
      if (Array.isArray(state?.cookies)) {
        jar.add(state.cookies);
      }
    }
    cookieStore = jarCookieStore(jar);
  }

  const clientCertificates = await resolveClientCertificates(rawClientCertificates, configDir);

  return {
    baseURL,
    extraHTTPHeaders,
    ignoreHTTPSErrors,
    cookies: cookieStore,
    timeout: options.timeout,
    userAgent,
    maxRedirects,
    failOnStatusCode,
    httpCredentials,
    proxy,
    clientCertificates,
  };
}

export async function createStandaloneRequestContext(
  options: APIRequestNewContextOptions = {}
): Promise<APIRequestContext> {
  assertSupportedOptions('request.newContext', options);
  const init = await buildRequestContextInit(options, {}, process.cwd());
  return new APIRequestContextImpl(init);
}
