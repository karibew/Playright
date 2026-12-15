import type {
  AccessibilityAuditOptions,
  AccessibilityAuditResult,
  AuditConfig,
  Page,
  PerformanceBudget,
  PerformanceBudgetResult,
  SecurityAuditOptions,
  SecurityAuditResult,
} from '../types.ts';
import { formatAccessibilityFailure, runAccessibilityAudit } from './a11y.ts';
import { formatPerformanceFailure, runPerformanceBudget } from './perf.ts';
import { formatSecurityFailure, runSecurityAudit } from './security.ts';

export {
  runAccessibilityAudit,
  formatAccessibilityFailure,
  runPerformanceBudget,
  formatPerformanceFailure,
  runSecurityAudit,
  formatSecurityFailure,
};

export interface CombinedAuditReport {
  passed: boolean;
  mode: 'fail' | 'warn';
  a11y?: AccessibilityAuditResult;
  perf?: PerformanceBudgetResult;
  security?: SecurityAuditResult;
  failures: string[];
}

const VALID_AUDIT_TOKENS = new Set([
  'all',
  'a11y',
  'accessibility',
  'perf',
  'performance',
  'security',
  'sec',
]);

const DEFAULT_PERF_BUDGET: PerformanceBudget = {
  lcpMs: 2500,
  cls: 0.1,
  fcpMs: 1800,
  totalTransferBytes: 3_000_000,
};

/**
 * Parse the CLI `--audit` / `PLAYRIGHT_AUDIT` string (e.g. "a11y,perf,security" or "all")
 * and merge it with `use.audit` from `playright.config.ts`.
 * Throws on unknown gate names so typos never silently skip CI quality gates.
 */
export function resolveAuditConfig(
  useAudit: AuditConfig | undefined,
  envAudit: string | undefined
): AuditConfig | undefined {
  const tokens = (envAudit ?? '')
    .split(',')
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);

  for (const tok of tokens) {
    if (!VALID_AUDIT_TOKENS.has(tok)) {
      throw new Error(
        `Unknown --audit gate "${tok}". Valid gates: a11y, perf, security, all`
      );
    }
  }

  if (!useAudit && tokens.length === 0) return undefined;

  const merged: AuditConfig = { ...(useAudit ?? {}) };
  const enableAll = tokens.includes('all');

  if (enableAll || tokens.includes('a11y') || tokens.includes('accessibility')) {
    if (!merged.a11y) merged.a11y = {};
  }
  if (enableAll || tokens.includes('perf') || tokens.includes('performance')) {
    if (!merged.perf || Object.keys(merged.perf).length === 0) {
      merged.perf = { ...DEFAULT_PERF_BUDGET };
    }
  }
  if (enableAll || tokens.includes('security') || tokens.includes('sec')) {
    if (!merged.security) merged.security = {};
  }

  if (!merged.a11y && !merged.perf && !merged.security) return undefined;
  return merged;
}

/**
 * Execute all enabled quality gates on a page after a passing test.
 */
export async function runConfiguredAudits(
  page: Page,
  config: AuditConfig
): Promise<CombinedAuditReport> {
  const mode = config.mode ?? 'fail';
  const failures: string[] = [];
  let a11y: AccessibilityAuditResult | undefined;
  let perf: PerformanceBudgetResult | undefined;
  let security: SecurityAuditResult | undefined;

  if (config.a11y) {
    const opts: AccessibilityAuditOptions = config.a11y === true ? {} : config.a11y;
    a11y = await runAccessibilityAudit(page, opts);
    if (!a11y.passed) {
      failures.push(formatAccessibilityFailure(a11y, opts.maxViolations ?? 0));
    }
  }

  if (config.perf) {
    const budget: PerformanceBudget = config.perf;
    perf = await runPerformanceBudget(page, budget);
    if (!perf.passed) {
      failures.push(formatPerformanceFailure(perf));
    }
  }

  if (config.security) {
    const opts: SecurityAuditOptions = config.security === true ? {} : config.security;
    security = await runSecurityAudit(page, opts);
    if (!security.passed) {
      failures.push(formatSecurityFailure(security, opts.failOnSeverity ?? 'high'));
    }
  }

  return {
    passed: failures.length === 0,
    mode,
    a11y,
    perf,
    security,
    failures,
  };
}
