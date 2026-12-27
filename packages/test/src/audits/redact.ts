/**
 * Canonical TypeScript secret redaction module (ADR-006).
 * Strictest union of all secret-detection and redaction patterns shared across
 * quality-gate audits (`audits/security.ts`), trace recording (`tracing.ts`),
 * and mock vault recording (`mock-vault.ts`).
 */

export const SENSITIVE_HEADER_NAMES = new Set([
  'authorization',
  'proxy-authorization',
  'cookie',
  'set-cookie',
  'x-api-key',
  'x-auth-token',
  'x-csrf-token',
  'x-xsrf-token',
  'x-session-token',
  'x-access-token',
  'api-key',
]);

export const SENSITIVE_QUERY_KEYS = new Set([
  'token',
  'code',
  'secret',
  'password',
  'passwd',
  'pwd',
  'key',
  'api_key',
  'apikey',
  'api-key',
  'access_token',
  'accesstoken',
  'access-token',
  'id_token',
  'idtoken',
  'id-token',
  'refresh_token',
  'refreshtoken',
  'refresh-token',
  'auth',
  'jwt',
  'session',
  'session_id',
  'session-id',
  'client_secret',
  'clientsecret',
  'client-secret',
  'private_key',
  'privatekey',
  'private-key',
  'signature',
  'sig',
  'x-api-key',
]);

export const SENSITIVE_BODY_KEYS = new Set([
  ...SENSITIVE_QUERY_KEYS,
  'authorization',
  'cookie',
  'credit_card',
  'creditcard',
  'card_number',
  'cardnumber',
  'cvv',
  'ssn',
  'otp',
  'pin',
  'passcode',
]);

export const SENSITIVE_INPUT_RE =
  /password|passwd|pwd|secret|token|otp|pin|passcode|api[_-]?key|cvv|ssn/i;

/**
 * Serializable secret detection patterns for browser-side passive security audits
 * (`audits/security.ts` `secret-in-storage`). Kept in one canonical place so patterns
 * never drift.
 */
export const BROWSER_STORAGE_SECRET_PATTERNS: ReadonlyArray<{
  name: string;
  source: string;
  flags: string;
}> = [
  { name: 'Stripe secret key', source: '\\b(?:sk_live_|rk_live_|whsec_)[A-Za-z0-9]{12,}\\b', flags: '' },
  { name: 'GitHub token', source: '\\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\\b', flags: '' },
  { name: 'AWS access key', source: '\\b(?:AKIA|ASIA)[0-9A-Z]{16}\\b', flags: '' },
  { name: 'Google API key', source: '\\bAIza[0-9A-Za-z_-]{35}\\b', flags: '' },
  { name: 'Private key block', source: '-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----', flags: '' },
  { name: 'Slack token', source: '\\bxox[baprs]-[A-Za-z0-9-]{10,}\\b', flags: '' },
  { name: 'AI provider API key', source: '\\bsk-(?:ant-|proj-)[A-Za-z0-9_-]{20,}\\b', flags: '' },
];

/** Sensitive URL query/fragment keys checked by passive security audits. */
export const SECURITY_AUDIT_URL_KEYS: readonly string[] = [
  'password',
  'passwd',
  'pwd',
  'secret',
  'api_key',
  'apikey',
  'api-key',
  'access_token',
  'refresh_token',
  'id_token',
  'private_key',
  'client_secret',
  'token',
  'auth',
  'jwt',
  'session_id',
  'sig',
  'signature',
];

export function isSensitiveHeaderName(name: string): boolean {
  return SENSITIVE_HEADER_NAMES.has(name.toLowerCase());
}

export function isSensitiveParamKey(key: string): boolean {
  const lower = key.toLowerCase();
  return SENSITIVE_QUERY_KEYS.has(lower) || SENSITIVE_INPUT_RE.test(lower);
}

export function isSensitiveBodyKey(key: string): boolean {
  const lower = key.toLowerCase();
  return SENSITIVE_BODY_KEYS.has(lower) || SENSITIVE_INPUT_RE.test(lower);
}

const INLINE_JSON_SECRET_KV_RE =
  /("(?:password|passwd|pwd|secret|token|api_key|apiKey|access_token|accessToken|refresh_token|refreshToken|id_token|idToken|cvv|ssn|credit_card|creditCard|card_number|cardNumber|authorization|private_key|privateKey|client_secret|clientSecret|cookie)"\s*:\s*")((?:\\.|[^"\\])*)(")/gi;

const INLINE_JSON_SECRET_NUM_RE =
  /("(?:cvv|ssn|credit_card|creditCard|card_number|cardNumber|pin)"\s*:\s*)(-?\d+(?:\.\d+)?)/gi;

/**
 * Redact inline secrets (JWTs, Bearer/Basic auth, PEM keys, provider API keys,
 * URL credentials, sensitive HTTP headers, embedded URL params, JSON credentials,
 * and password `<input>` value attributes).
 */
export function redactSecrets(input: string, placeholder = '[REDACTED]'): string {
  if (!input) return input;
  const jwtToken = placeholder === '[REDACTED]' ? '[REDACTED_JWT]' : placeholder;
  const keyToken = placeholder === '[REDACTED]' ? '[REDACTED_KEY]' : placeholder;
  const pemToken = placeholder === '[REDACTED]' ? '[REDACTED_PRIVATE_KEY]' : placeholder;
  const urlToken = placeholder === '[REDACTED]' ? 'REDACTED' : placeholder;

  let out = input;
  // URL userinfo credentials
  out = out.replace(/(\bhttps?:\/\/)([^/\s:@]+):([^/\s@]+)@/gi, `$1${urlToken}@`);
  // JWT tokens (header.payload.signature)
  out = out.replace(
    /\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b/g,
    jwtToken
  );
  // Bearer / Basic authorization tokens (skip already-redacted placeholders)
  out = out.replace(
    /\b(Bearer|Basic)\s+(?!<redacted>|\[REDACTED\])[A-Za-z0-9._~+/=-]{8,}/gi,
    `$1 ${placeholder}`
  );
  // PEM private key blocks
  out = out.replace(
    /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g,
    pemToken
  );
  // Known API key formats (Stripe, GitHub, AWS, Google, Slack, OpenAI/Anthropic)
  out = out.replace(
    /\b(?:[spr]k_(?:live|test)_[0-9A-Za-z_]{8,}|whsec_[0-9A-Za-z_]{12,})\b/g,
    keyToken
  );
  out = out.replace(
    /\b(?:gh[pousr]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,})\b/g,
    keyToken
  );
  out = out.replace(/\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/g, keyToken);
  out = out.replace(/\bAIza[0-9A-Za-z_-]{20,}\b/g, keyToken);
  out = out.replace(/\bxox[baprs]-[0-9A-Za-z-]{10,}\b/g, keyToken);
  out = out.replace(/\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b/g, keyToken);
  // Sensitive HTTP header lines
  out = out.replace(
    /\b(Authorization|Cookie|Set-Cookie|Proxy-Authorization|X-API-Key|X-Auth-Token|X-CSRF-Token|X-XSRF-Token|X-Session-Token|X-Access-Token|API-Key)\s*:\s*([^\r\n]+)/gi,
    `$1: ${placeholder}`
  );
  // Sensitive query/fragment parameters in embedded URLs
  out = out.replace(
    /([?&#])(token|access_token|id_token|refresh_token|api_key|apikey|api-key|secret|password|passwd|pwd|auth|jwt|client_secret|private_key|session_id|signature|sig|key)=([^&#\s"'<>]+)/gi,
    `$1$2=${urlToken}`
  );
  // JSON / key-value password, token, and card/PII literals
  out = out.replace(INLINE_JSON_SECRET_KV_RE, `$1${placeholder}$3`);
  out = out.replace(INLINE_JSON_SECRET_NUM_RE, `$1"${placeholder}"`);
  // Password input HTML value attributes (both attribute orders)
  out = out.replace(
    /(<input\b[^>]*\btype\s*=\s*["']?password["']?[^>]*\bvalue\s*=\s*)(["'])[^"']*\2/gi,
    `$1$2${placeholder}$2`
  );
  out = out.replace(
    /(<input\b[^>]*\bvalue\s*=\s*)(["'])[^"']*\2([^>]*\btype\s*=\s*["']?password["']?)/gi,
    `$1$2${placeholder}$2$3`
  );
  return out;
}

/**
 * Redact credentials, sensitive query parameters, and sensitive hash parameters from a URL string
 * before returning it in audit results, logs, traces, mock vaults, or persisted JSON attachments.
 */
export function redactUrl(rawUrl: string, placeholder = '<redacted>'): string {
  if (!rawUrl) return rawUrl;
  try {
    const u = new URL(rawUrl);
    if (u.username || u.password) {
      u.username = u.username ? placeholder : '';
      u.password = u.password ? placeholder : '';
    }
    for (const key of Array.from(u.searchParams.keys())) {
      if (isSensitiveParamKey(key)) {
        u.searchParams.set(key, placeholder);
      }
    }
    if (u.hash && u.hash.length > 1) {
      const hashBody = u.hash.slice(1);
      if (hashBody.includes('=')) {
        const hashParams = new URLSearchParams(hashBody);
        let changed = false;
        for (const key of Array.from(hashParams.keys())) {
          if (isSensitiveParamKey(key)) {
            hashParams.set(key, placeholder);
            changed = true;
          }
        }
        if (changed) {
          u.hash = '#' + hashParams.toString();
        }
      } else {
        const nextHash = redactSecrets(u.hash, placeholder);
        if (nextHash !== u.hash) {
          u.hash = nextHash;
        }
      }
    }
    return u.toString();
  } catch {
    return redactSecrets(rawUrl.split('?')[0].split('#')[0], placeholder);
  }
}

export function redactHeadersMap(
  headers: Record<string, string>,
  placeholder = '<redacted>'
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const key of Object.keys(headers).sort((a, b) =>
    a.toLowerCase().localeCompare(b.toLowerCase())
  )) {
    const kl = key.toLowerCase();
    if (SENSITIVE_HEADER_NAMES.has(kl)) {
      out[kl] = placeholder;
    } else {
      out[kl] = redactSecrets(headers[key], placeholder);
    }
  }
  return out;
}

function redactJsonValue(val: unknown, placeholder: string): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === 'string') return redactSecrets(val, placeholder);
  if (typeof val !== 'object') return val;
  if (Array.isArray(val)) return val.map((item) => redactJsonValue(item, placeholder));
  const obj = val as Record<string, unknown>;
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(obj)) {
    if (isSensitiveBodyKey(key)) {
      out[key] = placeholder;
    } else {
      out[key] = redactJsonValue(obj[key], placeholder);
    }
  }
  return out;
}

export function redactBodyTextCanonical(
  text: string,
  contentType?: string,
  placeholder = '<redacted>'
): string {
  if (!text) return text;
  const ct = (contentType || '').toLowerCase();
  const trimmed = text.trimStart();
  if (ct.includes('json') || trimmed.startsWith('{') || trimmed.startsWith('[')) {
    try {
      const parsed = JSON.parse(text);
      return JSON.stringify(redactJsonValue(parsed, placeholder));
    } catch {
      // Fall through to inline redaction
    }
  }
  if (ct.includes('form-urlencoded')) {
    const params = new URLSearchParams(text);
    const out = new URLSearchParams();
    for (const [k, v] of params.entries()) {
      if (isSensitiveBodyKey(k)) {
        out.append(k, placeholder);
      } else {
        out.append(k, redactSecrets(v, placeholder));
      }
    }
    return out.toString();
  }
  return redactSecrets(text, placeholder);
}
