import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  formatAccessibilityFailure,
  formatPerformanceFailure,
  formatSecurityFailure,
  resolveAuditConfig,
  runAccessibilityAudit,
  runConfiguredAudits,
  runPerformanceBudget,
  runSecurityAudit,
} from '../src/audits/index.ts';
import { redactUrl } from '../src/audits/redact.ts';
import type { Locator, Page } from '../src/types.ts';

function makeMockPage(opts: {
  evalResult?: unknown;
  evalSequence?: unknown[];
  cookies?: Array<{
    name: string;
    value: string;
    domain: string;
    path: string;
    expires: number;
    httpOnly: boolean;
    secure: boolean;
    sameSite: 'Strict' | 'Lax' | 'None';
  }>;
}): Page {
  let idx = 0;
  return {
    goto: async () => null,
    evaluate: async () => {
      if (opts.evalSequence) {
        return opts.evalSequence[idx++];
      }
      return opts.evalResult;
    },
    context: () => ({
      cookies: async () => opts.cookies ?? [],
    }),
  } as unknown as Page;
}

function makeMockLocator(evalResult: unknown): Locator {
  return {
    evaluate: async () => evalResult,
  } as unknown as Locator;
}

describe('Quality Gates — resolveAuditConfig', () => {
  it('returns undefined when neither config nor env is set', () => {
    assert.equal(resolveAuditConfig(undefined, undefined), undefined);
    assert.equal(resolveAuditConfig(undefined, '   '), undefined);
  });

  it('parses comma-separated CLI --audit tokens', () => {
    const cfg = resolveAuditConfig(undefined, 'a11y, security');
    assert.ok(cfg?.a11y);
    assert.ok(cfg?.security);
    assert.equal(cfg?.perf, undefined);
  });

  it('expands --audit=all to enable all three gates with sensible defaults', () => {
    const cfg = resolveAuditConfig(undefined, 'all');
    assert.ok(cfg?.a11y);
    assert.ok(cfg?.perf?.lcpMs);
    assert.ok(cfg?.security);
  });

  it('preserves explicit use.audit budgets while layering env tokens', () => {
    const cfg = resolveAuditConfig(
      { perf: { lcpMs: 1200 }, mode: 'warn' },
      'a11y'
    );
    assert.equal(cfg?.perf?.lcpMs, 1200);
    assert.equal(cfg?.mode, 'warn');
    assert.ok(cfg?.a11y);
  });

  it('throws on unknown --audit gate names instead of silently skipping', () => {
    assert.throws(() => resolveAuditConfig(undefined, 'a1ly'), /Unknown --audit gate "a1ly"/);
  });

  it('populates default perf budgets when use.audit.perf is empty and --audit=perf is passed', () => {
    const cfg = resolveAuditConfig({ perf: {} }, 'perf');
    assert.ok(cfg?.perf?.lcpMs);
  });

  it('redacts sensitive query, hash, and userinfo secrets from URLs', () => {
    assert.equal(
      redactUrl('https://alice:pw@app.example.com/cb?token=secret123&tab=home#access_token=xyz&step=2'),
      'https://%3Credacted%3E:%3Credacted%3E@app.example.com/cb?token=%3Credacted%3E&tab=home#access_token=%3Credacted%3E&step=2'
    );
  });
});

describe('Quality Gates — Accessibility Audit', () => {
  it('filters violations by standard level and minImpact', async () => {
    const page = makeMockPage({
      evalResult: {
        url: 'http://localhost:3000/',
        checkedNodes: 42,
        violations: [
          {
            ruleId: 'image-alt',
            level: 'A',
            impact: 'critical',
            wcag: '1.1.1',
            message: '<img> missing alt',
            selector: 'img.hero',
            html: '<img class="hero" src="/a.png">',
            help: 'Add alt',
          },
          {
            ruleId: 'heading-order',
            level: 'AA',
            impact: 'moderate',
            wcag: '1.3.1',
            message: 'Skipped heading',
            selector: 'h3',
            html: '<h3>Sub</h3>',
            help: 'Use h2',
          },
          {
            ruleId: 'color-contrast',
            level: 'AAA',
            impact: 'serious',
            wcag: '1.4.6',
            message: 'AAA contrast',
            selector: 'p',
            html: '<p>Text</p>',
            help: 'Increase contrast',
          },
        ],
      },
    });

    // wcag21aa + minImpact serious -> only image-alt (critical, A) remains
    const seriousOnly = await runAccessibilityAudit(page, {
      standard: 'wcag21aa',
      minImpact: 'serious',
    });
    assert.equal(seriousOnly.passed, false);
    assert.equal(seriousOnly.violations.length, 1);
    assert.equal(seriousOnly.violations[0].ruleId, 'image-alt');

    // maxViolations: 1 -> passes
    const allowedOne = await runAccessibilityAudit(page, {
      standard: 'wcag21aa',
      minImpact: 'serious',
      maxViolations: 1,
    });
    assert.equal(allowedOne.passed, true);

    // wcag21aaa + minImpact moderate -> all 3 remain
    const aaaAll = await runAccessibilityAudit(page, {
      standard: 'wcag21aaa',
      minImpact: 'moderate',
    });
    assert.equal(aaaAll.violations.length, 3);

    const formatted = formatAccessibilityFailure(seriousOnly, 0);
    assert.match(formatted, /\[CRITICAL\] image-alt \(WCAG 1\.1\.1\)/);
    assert.match(formatted, /Selector: img\.hero/);
  });

  it('supports locator targets', async () => {
    const loc = makeMockLocator({
      url: 'http://localhost:3000/modal',
      checkedNodes: 5,
      violations: [],
    });
    const res = await runAccessibilityAudit(loc);
    assert.equal(res.passed, true);
    assert.equal(res.checkedNodes, 5);
  });
});

describe('Quality Gates — Performance Budgets', () => {
  it('flags metrics exceeding budget and ignores unavailable null metrics', async () => {
    const page = makeMockPage({
      evalResult: {
        url: 'http://localhost:3000/dashboard',
        ttfbMs: 120,
        fcpMs: 900,
        lcpMs: 3100,
        cls: 0.22,
        domContentLoadedMs: 1100,
        loadMs: 1500,
        totalTransferBytes: 2_200_000,
        scriptBytes: 400_000,
        requestCount: 35,
        longTaskCount: 1,
        jsHeapBytes: null,
      },
    });

    const res = await runPerformanceBudget(page, {
      lcpMs: 2500,
      cls: 0.1,
      totalTransferBytes: 1_500_000,
      jsHeapBytes: 50_000_000, // null metric should not falsely breach
    });

    assert.equal(res.passed, false);
    assert.deepEqual(
      res.breaches.map((b) => b.metric),
      ['lcpMs', 'cls', 'totalTransferBytes']
    );

    const msg = formatPerformanceFailure(res);
    assert.match(msg, /lcpMs: 3100ms \(budget: <= 2500ms\)/);
    assert.match(msg, /cls: 0\.22 \(budget: <= 0\.1\)/);
  });
});

describe('Quality Gates — Passive Security Audit', () => {
  it('combines DOM findings and insecure auth cookies respecting failOnSeverity', async () => {
    const page = makeMockPage({
      evalResult: {
        url: 'https://app.example.com/settings',
        proto: 'https:',
        isLocalhost: false,
        findings: [
          {
            ruleId: 'inline-event-handlers',
            severity: 'low',
            message: 'Found 1 inline handler',
            location: 'button',
            help: 'Use addEventListener',
          },
          {
            ruleId: 'secret-in-storage',
            severity: 'critical',
            message: 'Stripe live key in localStorage',
            location: 'localStorage.stripeKey',
            help: 'Remove secret',
          },
        ],
      },
      cookies: [
        {
          name: 'session_id',
          value: 'abc',
          domain: 'app.example.com',
          path: '/',
          expires: -1,
          httpOnly: false,
          secure: false,
          sameSite: 'None',
        },
        {
          name: 'XSRF-TOKEN',
          value: 'csrf-val',
          domain: 'app.example.com',
          path: '/',
          expires: -1,
          httpOnly: false,
          secure: true,
          sameSite: 'Lax',
        },
        {
          name: 'theme',
          value: 'dark',
          domain: 'app.example.com',
          path: '/',
          expires: -1,
          httpOnly: false,
          secure: false,
          sameSite: 'Lax',
        },
      ],
    });

    const res = await runSecurityAudit(page, { failOnSeverity: 'high' });
    assert.equal(res.passed, false);
    // theme cookie is non-auth; XSRF-TOKEN is a valid double-submit CSRF cookie (exempt from HttpOnly); session_id is flagged
    const cookieFindings = res.findings.filter((f) => f.ruleId === 'insecure-cookie');
    assert.equal(cookieFindings.length, 1);
    assert.equal(cookieFindings[0].location, 'cookie:session_id');
    assert.equal(cookieFindings[0].severity, 'high');
    assert.match(cookieFindings[0].message, /HttpOnly, Secure, SameSite/);

    const formatted = formatSecurityFailure(res, 'high');
    assert.match(formatted, /\[CRITICAL\] secret-in-storage/);
    assert.match(formatted, /\[HIGH\] insecure-cookie/);
    assert.doesNotMatch(formatted, /inline-event-handlers/);
  });

  it('runs all configured audits together via runConfiguredAudits', async () => {
    const page = makeMockPage({
      evalSequence: [
        { url: 'http://localhost:3000/', checkedNodes: 10, violations: [] },
        {
          url: 'http://localhost:3000/',
          ttfbMs: 50,
          fcpMs: 200,
          lcpMs: 400,
          cls: 0,
          domContentLoadedMs: 250,
          loadMs: 300,
          totalTransferBytes: 50_000,
          scriptBytes: 10_000,
          requestCount: 4,
          longTaskCount: 0,
          jsHeapBytes: null,
        },
        { url: 'http://localhost:3000/', proto: 'http:', isLocalhost: true, findings: [] },
      ],
    });

    const report = await runConfiguredAudits(page, {
      a11y: true,
      perf: { lcpMs: 2500, cls: 0.1 },
      security: true,
    });
    assert.equal(report.passed, true);
    assert.equal(report.failures.length, 0);
    assert.ok(report.a11y?.passed);
    assert.ok(report.perf?.passed);
    assert.ok(report.security?.passed);
  });
});
