import type {
  Page,
  SecurityAuditOptions,
  SecurityAuditResult,
  SecurityFinding,
  SecuritySeverity,
} from '../types.ts';
import { redactUrl } from './redact.ts';

const SEVERITY_RANK: Record<SecuritySeverity, number> = {
  low: 1,
  medium: 2,
  high: 3,
  critical: 4,
};

/**
 * Run passive security & privacy checks on the current page and origin-scoped cookies.
 * Zero external dependencies; works on Chromium and macOS WebKit (including opaque origins).
 */
export async function runSecurityAudit(
  page: Page,
  options: SecurityAuditOptions = {}
): Promise<SecurityAuditResult> {
  const failOnSeverity: SecuritySeverity = options.failOnSeverity ?? 'high';
  const allowHttpLocalhost = options.allowHttpLocalhost ?? true;
  const allowedThirdPartyHosts = (options.allowedThirdPartyHosts ?? []).map((h) => h.toLowerCase());
  const disableChecks = new Set(options.disableChecks ?? []);

  const domScan = await page.evaluate(
    (cfg: {
      allowHttpLocalhost: boolean;
      allowedThirdPartyHosts: string[];
      disabled: string[];
    }) => {
      const disabled = new Set(cfg.disabled);
      const findings: SecurityFinding[] = [];
      const href = window.location.href;
      const proto = window.location.protocol;
      const host = window.location.hostname.toLowerCase();
      const isLocalhost =
        host === 'localhost' ||
        host === '127.0.0.1' ||
        host === '::1' ||
        host.endsWith('.localhost');

      const stripQuery = (raw: string): string => raw.split('?')[0].split('#')[0].slice(0, 120);

      const add = (
        ruleId: string,
        severity: SecuritySeverity,
        message: string,
        location: string,
        help: string
      ) => {
        if (disabled.has(ruleId)) return;
        findings.push({ ruleId, severity, message, location, help });
      };

      // 1. secret-in-storage (getter wrapped in try/catch for opaque origins: data:, about:blank, sandbox)
      const SECRET_PATTERNS: Array<{ name: string; re: RegExp }> = [
        { name: 'Stripe live key', re: /\bsk_live_[A-Za-z0-9]{16,}\b/ },
        { name: 'GitHub token', re: /\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b/ },
        { name: 'AWS access key', re: /\bAKIA[0-9A-Z]{16}\b/ },
        { name: 'Private key block', re: /-----BEGIN [A-Z ]*PRIVATE KEY-----/ },
        { name: 'Slack token', re: /\bxox[baprs]-[A-Za-z0-9-]{10,}\b/ },
      ];
      const scanStorage = (getter: () => Storage, label: string) => {
        try {
          const store = getter();
          if (!store) return;
          for (let i = 0; i < store.length; i++) {
            const k = store.key(i);
            if (!k) continue;
            const v = store.getItem(k) ?? '';
            for (const pat of SECRET_PATTERNS) {
              if (pat.re.test(v)) {
                add(
                  'secret-in-storage',
                  'critical',
                  `Potential ${pat.name} stored in ${label}["${k}"]`,
                  `${label}.${k}`,
                  'Never persist long-lived secret keys in browser storage; keep secrets server-side or in HttpOnly cookies'
                );
                break;
              }
            }
          }
        } catch {
          // opaque origin (data:, about:blank, sandboxed iframe)
        }
      };
      scanStorage(() => window.localStorage, 'localStorage');
      scanStorage(() => window.sessionStorage, 'sessionStorage');

      // 2. secret-in-url (inspects both searchParams and OAuth/SPA hash params)
      try {
        const u = new URL(href);
        const sensitiveKeys = new Set([
          'password',
          'passwd',
          'pwd',
          'secret',
          'api_key',
          'apikey',
          'access_token',
          'refresh_token',
          'id_token',
          'private_key',
          'token',
        ]);
        for (const [k, v] of u.searchParams.entries()) {
          if (sensitiveKeys.has(k.toLowerCase()) && v.trim().length > 0) {
            add(
              'secret-in-url',
              'high',
              `Sensitive query parameter "${k}" exposed in URL`,
              `${u.origin}${u.pathname}?${k}=<redacted>`,
              'Move credentials and tokens out of URL query parameters into Authorization headers or POST bodies'
            );
          }
        }
        if (u.hash && u.hash.includes('=')) {
          const hashParams = new URLSearchParams(u.hash.slice(1));
          for (const [k, v] of hashParams.entries()) {
            if (sensitiveKeys.has(k.toLowerCase()) && v.trim().length > 0) {
              add(
                'secret-in-url',
                'high',
                `Sensitive hash parameter "${k}" exposed in URL fragment`,
                `${u.origin}${u.pathname}#${k}=<redacted>`,
                'Use Authorization Code + PKCE instead of returning tokens in URL fragments'
              );
            }
          }
        }
      } catch {
        // non-standard URL
      }

      // 3. mixed-content (DOM subresources + actual loaded PerformanceResourceTiming entries; skips metadata <link rel="canonical">)
      if (proto === 'https:') {
        const seenMixed = new Set<string>();
        const subresources = document.querySelectorAll(
          'script[src], iframe[src], img[src], video[src], audio[src], source[src], link[rel~="stylesheet"][href], link[rel~="preload"][href]'
        );
        subresources.forEach((el) => {
          const attr = el.hasAttribute('src') ? 'src' : 'href';
          const val = (el.getAttribute(attr) ?? '').trim();
          if (/^http:\/\//i.test(val)) {
            const loc = stripQuery(val);
            if (!seenMixed.has(loc)) {
              seenMixed.add(loc);
              add(
                'mixed-content',
                'high',
                `Insecure http:// subresource loaded on HTTPS page (<${el.tagName.toLowerCase()} ${attr}>)`,
                loc,
                'Serve all subresources over https://'
              );
            }
          }
        });
        const perfRes = performance.getEntriesByType('resource') as PerformanceResourceTiming[];
        for (const r of perfRes) {
          if (/^http:\/\//i.test(r.name)) {
            const loc = stripQuery(r.name);
            if (!seenMixed.has(loc)) {
              seenMixed.add(loc);
              add(
                'mixed-content',
                'high',
                `Insecure http:// network resource (${r.initiatorType || 'resource'}) loaded on HTTPS page`,
                loc,
                'Serve all XHR, fetch, and subresource URLs over https://'
              );
            }
          }
        }
      }

      // 5. unsafe-target-blank (case-insensitive target, accepts rel="noopener" OR rel="noreferrer")
      document.querySelectorAll('a[target][href]').forEach((a) => {
        if ((a.getAttribute('target') ?? '').toLowerCase() !== '_blank') return;
        const hrefAttr = (a.getAttribute('href') ?? '').trim();
        let isCrossOrigin = false;
        try {
          const parsed = new URL(hrefAttr, href);
          isCrossOrigin = parsed.origin !== window.location.origin;
        } catch {
          isCrossOrigin = false;
        }
        if (isCrossOrigin) {
          const rel = (a.getAttribute('rel') ?? '').toLowerCase().split(/\s+/);
          if (!rel.includes('noopener') && !rel.includes('noreferrer')) {
            add(
              'unsafe-target-blank',
              'medium',
              'Cross-origin link with target="_blank" is missing rel="noopener" or rel="noreferrer"',
              stripQuery(hrefAttr),
              'Add rel="noopener noreferrer" to cross-origin target="_blank" links'
            );
          }
        }
      });

      // 6. inline-event-handlers (scans all on* attributes across the DOM)
      if (!disabled.has('inline-event-handlers')) {
        let inlineCount = 0;
        let firstTag = '';
        const all = document.querySelectorAll('*');
        for (const el of Array.from(all)) {
          for (const attr of Array.from(el.attributes)) {
            if (attr.name.length > 2 && attr.name.startsWith('on')) {
              inlineCount++;
              if (!firstTag) firstTag = `${el.tagName.toLowerCase()}[${attr.name}]`;
            }
          }
        }
        if (inlineCount > 0) {
          add(
            'inline-event-handlers',
            'low',
            `Found ${inlineCount} inline DOM event handler attribute(s) (blocks strict CSP)`,
            firstTag,
            'Replace inline on* attributes with addEventListener() so script-src can drop unsafe-inline'
          );
        }
      }

      // 7. password-over-http (password input on non-HTTPS, non-localhost page)
      const pwdInputs = document.querySelectorAll('input[type="password"]');
      if (pwdInputs.length > 0 && proto === 'http:' && !(cfg.allowHttpLocalhost && isLocalhost)) {
        add(
          'password-over-http',
          'high',
          'Password input rendered on an unencrypted http:// page',
          stripQuery(href),
          'Serve pages with password inputs over HTTPS'
        );
      }

      // 8. unapproved-third-party (opt-in when allowlist provided)
      if (cfg.allowedThirdPartyHosts.length > 0) {
        const allowed = new Set(cfg.allowedThirdPartyHosts);
        const seen = new Set<string>();
        const resources = performance.getEntriesByType('resource') as PerformanceResourceTiming[];
        for (const r of resources) {
          try {
            const u = new URL(r.name);
            const rHost = u.hostname.toLowerCase();
            if (rHost && rHost !== host && !allowed.has(rHost) && !seen.has(rHost)) {
              seen.add(rHost);
              add(
                'unapproved-third-party',
                'medium',
                `Request sent to unapproved third-party host "${rHost}"`,
                stripQuery(r.name),
                'Add trusted hosts to allowedThirdPartyHosts or remove the third-party request'
              );
            }
          } catch {
            // ignore
          }
        }
      }

      return { findings, url: href, proto, isLocalhost };
    },
    {
      allowHttpLocalhost,
      allowedThirdPartyHosts,
      disabled: Array.from(disableChecks),
    }
  );

  const findings: SecurityFinding[] = [...domScan.findings];

  // 4. insecure-cookie (scoped to current page URL; double-submit CSRF cookies exempt from HttpOnly)
  if (
    !disableChecks.has('insecure-cookie') &&
    (domScan.proto === 'http:' || domScan.proto === 'https:')
  ) {
    try {
      const cookies = await page.context().cookies([domScan.url]);
      const authCookieRe = /(?:session|sid|token|auth|jwt)/i;
      const csrfCookieRe = /(?:csrf|xsrf)/i;
      for (const c of cookies) {
        const isCsrf = csrfCookieRe.test(c.name);
        if (!authCookieRe.test(c.name) && !isCsrf) continue;
        const missing: string[] = [];
        if (!isCsrf && !c.httpOnly) missing.push('HttpOnly');
        if (domScan.proto === 'https:' && !c.secure) missing.push('Secure');
        if (!c.sameSite || c.sameSite === 'None') {
          if (domScan.proto === 'https:' || !allowHttpLocalhost || !domScan.isLocalhost) {
            missing.push('SameSite=Lax|Strict');
          }
        }
        if (missing.length > 0) {
          const sev: SecuritySeverity = !isCsrf && !c.httpOnly ? 'high' : 'medium';
          findings.push({
            ruleId: 'insecure-cookie',
            severity: sev,
            message: `Auth-like cookie "${c.name}" is missing ${missing.join(', ')}`,
            location: `cookie:${c.name}`,
            help: 'Set HttpOnly (for session cookies), Secure (on HTTPS), and SameSite=Lax or Strict',
          });
        }
      }
    } catch {
      // ignore if context closed
    }
  }

  const threshold = SEVERITY_RANK[failOnSeverity];
  const failing = findings.filter((f) => SEVERITY_RANK[f.severity] >= threshold);

  return {
    passed: failing.length === 0,
    url: redactUrl(domScan.url),
    findings,
  };
}

export function formatSecurityFailure(
  result: SecurityAuditResult,
  failOnSeverity: SecuritySeverity = 'high'
): string {
  const threshold = SEVERITY_RANK[failOnSeverity];
  const failing = result.findings.filter((f) => SEVERITY_RANK[f.severity] >= threshold);
  const lines = [
    `Security audit failed with ${failing.length} finding(s) at severity >= ${failOnSeverity} on ${result.url}:`,
  ];
  for (const f of failing.slice(0, 15)) {
    lines.push(`  [${f.severity.toUpperCase()}] ${f.ruleId} — ${f.message}`);
    lines.push(`    Location: ${f.location}`);
    lines.push(`    Fix:      ${f.help}`);
  }
  return lines.join('\n');
}
