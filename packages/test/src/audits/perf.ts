import type {
  Page,
  PerformanceBudget,
  PerformanceBudgetBreach,
  PerformanceBudgetResult,
  PerformanceMetrics,
} from '../types.ts';
import { redactUrl } from './redact.ts';

/**
 * Collect real browser Performance API metrics (Navigation Timing L2, Paint Timing,
 * buffered LCP, Core Web Vitals session-window CLS, Resource Timing, and optional JS heap)
 * and evaluate against the supplied budget. Works on both Chromium and macOS WebKit;
 * unsupported metrics on a given engine return `null` rather than falsely reporting `0`.
 */
export async function runPerformanceBudget(
  page: Page,
  budget: PerformanceBudget
): Promise<PerformanceBudgetResult> {
  const rawMetrics: PerformanceMetrics = await page.evaluate(async () => {
    const nav = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined;
    const paints = performance.getEntriesByType('paint');
    const fcpEntry = paints.find((p) => p.name === 'first-contentful-paint');
    const resources = performance.getEntriesByType('resource') as PerformanceResourceTiming[];

    let totalTransferBytes = nav && typeof nav.transferSize === 'number' ? nav.transferSize : 0;
    let scriptBytes = 0;
    for (const r of resources) {
      const sz =
        typeof r.transferSize === 'number' && r.transferSize > 0
          ? r.transferSize
          : typeof r.encodedBodySize === 'number'
            ? r.encodedBodySize
            : 0;
      totalTransferBytes += sz;
      if (r.initiatorType === 'script' || /\.m?js(?:\?|$)/i.test(r.name)) {
        scriptBytes += sz;
      }
    }

    const supportedTypes: readonly string[] =
      typeof PerformanceObserver !== 'undefined' &&
      Array.isArray(PerformanceObserver.supportedEntryTypes)
        ? PerformanceObserver.supportedEntryTypes
        : [];

    const collectBuffered = <T extends PerformanceEntry>(type: string): Promise<T[] | null> =>
      new Promise((resolve) => {
        if (typeof PerformanceObserver === 'undefined' || !supportedTypes.includes(type)) {
          resolve(null);
          return;
        }
        const entries: T[] = [];
        try {
          const obs = new PerformanceObserver((list) => {
            entries.push(...(list.getEntries() as T[]));
          });
          obs.observe({ type, buffered: true } as PerformanceObserverInit);
          setTimeout(() => {
            try {
              obs.disconnect();
            } catch {
              // ignore
            }
            resolve(entries);
          }, 30);
        } catch {
          resolve(null);
        }
      });

    const [lcpEntries, clsEntries] = await Promise.all([
      collectBuffered<PerformanceEntry>('largest-contentful-paint'),
      collectBuffered<PerformanceEntry & { value?: number; hadRecentInput?: boolean }>('layout-shift'),
    ]);

    const lcpMs =
      lcpEntries && lcpEntries.length > 0
        ? Math.round(lcpEntries[lcpEntries.length - 1].startTime)
        : null;

    // Core Web Vitals CLS: maximum session window (gap <= 1000ms, max window duration <= 5000ms)
    let cls: number | null = null;
    if (clsEntries !== null) {
      let maxSession = 0;
      let curSession = 0;
      let sessionStart = 0;
      let prevTime = 0;
      for (const entry of clsEntries) {
        if (entry.hadRecentInput || typeof entry.value !== 'number') continue;
        if (
          curSession === 0 ||
          entry.startTime - prevTime > 1000 ||
          entry.startTime - sessionStart > 5000
        ) {
          curSession = entry.value;
          sessionStart = entry.startTime;
        } else {
          curSession += entry.value;
        }
        prevTime = entry.startTime;
        if (curSession > maxSession) maxSession = curSession;
      }
      cls = Number(maxSession.toFixed(4));
    }

    // Long tasks are not buffered by the W3C spec; read any page-tracked array if present, else null
    const trackedLongTasks = (window as unknown as { __playrightLongTasks?: number }).__playrightLongTasks;
    const longTaskCount = typeof trackedLongTasks === 'number' ? trackedLongTasks : null;

    const mem = (performance as unknown as { memory?: { usedJSHeapSize?: number } }).memory;
    const jsHeapBytes =
      mem && typeof mem.usedJSHeapSize === 'number' ? Math.round(mem.usedJSHeapSize) : null;

    const ttfbMs =
      nav && typeof nav.responseStart === 'number' && nav.responseStart > 0
        ? Math.max(0, Math.round(nav.responseStart))
        : null;
    const domContentLoadedMs =
      nav && typeof nav.domContentLoadedEventEnd === 'number' && nav.domContentLoadedEventEnd > 0
        ? Math.max(0, Math.round(nav.domContentLoadedEventEnd))
        : null;
    const loadMs =
      nav && typeof nav.loadEventEnd === 'number' && nav.loadEventEnd > 0
        ? Math.max(0, Math.round(nav.loadEventEnd))
        : null;

    return {
      url: window.location.href,
      ttfbMs,
      fcpMs: fcpEntry ? Math.round(fcpEntry.startTime) : null,
      lcpMs,
      cls,
      domContentLoadedMs,
      loadMs,
      totalTransferBytes: Math.round(totalTransferBytes),
      scriptBytes: Math.round(scriptBytes),
      requestCount: resources.length + (nav ? 1 : 0),
      longTaskCount,
      jsHeapBytes,
    };
  });

  const metrics: PerformanceMetrics = {
    ...rawMetrics,
    url: redactUrl(rawMetrics.url),
  };

  const breaches: PerformanceBudgetBreach[] = [];
  const check = (
    metric: keyof PerformanceBudget,
    actual: number | null,
    limit: number | undefined,
    unit: string
  ) => {
    if (limit === undefined || actual === null) return;
    if (actual > limit) {
      breaches.push({ metric, actual, budget: limit, unit });
    }
  };

  check('lcpMs', metrics.lcpMs, budget.lcpMs, 'ms');
  check('cls', metrics.cls, budget.cls, '');
  check('fcpMs', metrics.fcpMs, budget.fcpMs, 'ms');
  check('ttfbMs', metrics.ttfbMs, budget.ttfbMs, 'ms');
  check('domContentLoadedMs', metrics.domContentLoadedMs, budget.domContentLoadedMs, 'ms');
  check('loadMs', metrics.loadMs, budget.loadMs, 'ms');
  check('totalTransferBytes', metrics.totalTransferBytes, budget.totalTransferBytes, 'B');
  check('scriptBytes', metrics.scriptBytes, budget.scriptBytes, 'B');
  check('requestCount', metrics.requestCount, budget.requestCount, '');
  check('longTaskCount', metrics.longTaskCount, budget.longTaskCount, '');
  check('jsHeapBytes', metrics.jsHeapBytes, budget.jsHeapBytes, 'B');

  return {
    passed: breaches.length === 0,
    metrics,
    breaches,
  };
}

export function formatPerformanceFailure(result: PerformanceBudgetResult): string {
  const lines = [
    `Performance budget exceeded (${result.breaches.length} metric(s)) on ${result.metrics.url}:`,
  ];
  for (const b of result.breaches) {
    lines.push(`  - ${b.metric}: ${b.actual}${b.unit} (budget: <= ${b.budget}${b.unit})`);
  }
  return lines.join('\n');
}
