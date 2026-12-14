/**
 * Cookie storage for API request contexts (`request` fixture, `playwright.request.newContext`):
 * seeded from `storageState`, updated from `Set-Cookie`, sent back on matching requests, and
 * exported by `storageState()`, as Playwright's APIRequestContext does.
 */

export interface JarCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  /** Unix seconds; -1 for a session cookie. */
  expires: number;
  httpOnly: boolean;
  secure: boolean;
  sameSite: 'Strict' | 'Lax' | 'None';
}

export interface StorageStateLike {
  cookies?: Array<Partial<JarCookie> & { name: string; value: string; url?: string }>;
  origins?: Array<{
    origin: string;
    localStorage?: Array<{ name: string; value: string }>;
    indexedDB?: unknown[];
  }>;
}

function domainMatches(host: string, cookieDomain: string): boolean {
  const d = cookieDomain.replace(/^\./, '').toLowerCase();
  const h = host.toLowerCase();
  if (h === d) return true;
  // A leading dot (or a Domain attribute) makes the cookie valid for subdomains too.
  return cookieDomain.startsWith('.') && h.endsWith('.' + d);
}

function pathMatches(requestPath: string, cookiePath: string): boolean {
  if (requestPath === cookiePath) return true;
  if (!requestPath.startsWith(cookiePath)) return false;
  return cookiePath.endsWith('/') || requestPath[cookiePath.length] === '/';
}

function defaultPath(url: URL): string {
  const p = url.pathname;
  if (!p.startsWith('/') || p.lastIndexOf('/') === 0) return '/';
  return p.slice(0, p.lastIndexOf('/'));
}

/** Hosts a secure cookie is sent to over http, as Playwright treats them. */
function isLocalHost(host: string): boolean {
  return (
    host === 'localhost' ||
    host.endsWith('.localhost') ||
    host === '[::1]' ||
    /^127\.\d+\.\d+\.\d+$/.test(host)
  );
}

export class CookieJar {
  private cookies: JarCookie[] = [];

  add(cookies: StorageStateLike['cookies']): void {
    for (const c of cookies ?? []) {
      let domain = c.domain;
      let path = c.path;
      let secure = c.secure;
      if (c.url) {
        const u = new URL(c.url);
        domain = domain ?? u.hostname;
        path = path ?? '/';
        secure = secure ?? u.protocol === 'https:';
      }
      if (!domain) continue;
      this.upsert({
        name: c.name,
        value: c.value,
        domain: domain.toLowerCase(),
        path: path ?? '/',
        expires: c.expires ?? -1,
        httpOnly: !!c.httpOnly,
        secure: !!secure,
        sameSite: c.sameSite ?? 'Lax',
      });
    }
  }

  private upsert(cookie: JarCookie): void {
    this.cookies = this.cookies.filter(
      (c) => !(c.name === cookie.name && c.domain === cookie.domain && c.path === cookie.path)
    );
    const expired = cookie.expires !== -1 && cookie.expires * 1000 <= Date.now();
    if (!expired) this.cookies.push(cookie);
  }

  /** Records the `Set-Cookie` headers of a response to `url` (expired ones delete). */
  storeFromResponse(url: string, setCookies: string[]): void {
    for (const cookie of CookieJar.parseSetCookies(url, setCookies)) this.upsert(cookie);
  }

  /** Parses `Set-Cookie` headers of a response to `url`, expired cookies (deletions) included. */
  static parseSetCookies(url: string, setCookies: string[]): JarCookie[] {
    const u = new URL(url);
    const host = u.hostname.toLowerCase();
    const out: JarCookie[] = [];
    for (const raw of setCookies) {
      const parts = raw.split(';');
      const first = parts.shift() ?? '';
      const eq = first.indexOf('=');
      if (eq <= 0) continue;
      const cookie: JarCookie = {
        name: first.slice(0, eq).trim(),
        value: first.slice(eq + 1).trim(),
        domain: host,
        path: defaultPath(u),
        expires: -1,
        httpOnly: false,
        secure: false,
        sameSite: 'Lax',
      };
      let maxAgeSeen = false;
      for (const attr of parts) {
        const [k, ...v] = attr.split('=');
        const key = k.trim().toLowerCase();
        const val = v.join('=').trim();
        if (key === 'domain' && val) cookie.domain = '.' + val.replace(/^\./, '').toLowerCase();
        else if (key === 'path' && val.startsWith('/')) cookie.path = val;
        else if (key === 'max-age') {
          const n = Number(val);
          if (Number.isFinite(n)) {
            cookie.expires = n <= 0 ? 0 : Math.floor(Date.now() / 1000) + n;
            maxAgeSeen = true;
          }
        } else if (key === 'expires' && !maxAgeSeen) {
          const t = Date.parse(val);
          if (!Number.isNaN(t)) cookie.expires = Math.floor(t / 1000);
        } else if (key === 'httponly') cookie.httpOnly = true;
        else if (key === 'secure') cookie.secure = true;
        else if (key === 'samesite') {
          const s = val.toLowerCase();
          cookie.sameSite = s === 'strict' ? 'Strict' : s === 'none' ? 'None' : 'Lax';
        }
      }
      if (cookie.domain.startsWith('.')) {
        const bare = cookie.domain.slice(1);
        // `Domain=<host>` is the host itself; any other domain must cover the host and not be
        // a top-level name (`Domain=com`).
        if (bare === host) cookie.domain = host === 'localhost' || !bare.includes('.') ? host : cookie.domain;
        else if (!bare.includes('.') || !domainMatches(host, cookie.domain)) continue;
      }
      out.push(cookie);
    }
    return out;
  }

  /** The `Cookie` header for a request to `url`, or undefined when no cookie applies. */
  headerFor(url: string): string | undefined {
    const u = new URL(url);
    const now = Date.now() / 1000;
    const matching = this.cookies.filter(
      (c) =>
        (c.expires === -1 || c.expires > now) &&
        domainMatches(u.hostname, c.domain) &&
        pathMatches(u.pathname || '/', c.path) &&
        (!c.secure || u.protocol === 'https:' || isLocalHost(u.hostname))
    );
    if (matching.length === 0) return undefined;
    // Longer paths first, as browsers send them.
    matching.sort((a, b) => b.path.length - a.path.length);
    return matching.map((c) => `${c.name}=${c.value}`).join('; ');
  }

  all(): JarCookie[] {
    const now = Date.now() / 1000;
    return this.cookies.filter((c) => c.expires === -1 || c.expires > now).map((c) => ({ ...c }));
  }
}
