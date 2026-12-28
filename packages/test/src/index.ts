import type {
  AccessibilityAuditOptions,
  AccessibilityAuditResult,
  APIRequest,
  Locator,
  Page,
  PerformanceBudget,
  PerformanceBudgetResult,
  PlayRightConfig,
  PlayRightUseOptions,
  SecurityAuditOptions,
  SecurityAuditResult,
} from './types.ts';
import { createStandaloneRequestContext } from './apiRequest.ts';

export const request: APIRequest = {
  newContext: createStandaloneRequestContext,
};

/** Playwright-compatible `TimeoutError` class (`import { errors } from '@playwright/test'`). */
export class TimeoutError extends Error {
  constructor(message?: string) {
    super(message);
    this.name = 'TimeoutError';
  }
}

export const errors = { TimeoutError };

export interface BrowserType {
  name(): 'chromium' | 'webkit' | 'firefox';
  launch(options?: Record<string, unknown>): Promise<never>;
  connect(wsEndpoint: string, options?: Record<string, unknown>): Promise<never>;
  connectOverCDP(endpointURL: string, options?: Record<string, unknown>): Promise<never>;
  executablePath(): string;
}

function makeBrowserType(engine: 'chromium' | 'webkit' | 'firefox'): BrowserType {
  const unsupported = (method: string) => () =>
    Promise.reject(
      new Error(
        `PlayRight manages browsers via its daemon; ${engine}.${method}() is not supported directly. Use the \`browser\`, \`context\`, or \`page\` test fixtures instead.`
      )
    );
  return {
    name: () => engine,
    launch: unsupported('launch'),
    connect: unsupported('connect'),
    connectOverCDP: unsupported('connectOverCDP'),
    executablePath: () => '',
  };
}

export const chromium: BrowserType = makeBrowserType('chromium');
export const webkit: BrowserType = makeBrowserType('webkit');
export const firefox: BrowserType = makeBrowserType('firefox');

export { expect, mergeExpects } from './expect.ts';
export type {
  CustomMatcher,
  CustomMatchers,
  ExpectFn,
  ExpectMatcherState,
  ExpectMatcherUtils,
  MatcherReturnType,
} from './expect.ts';
import { test, mergeTests } from './runner.ts';
export { test, mergeTests };
export default test;
export type { TestType } from './runner.ts';
export { selectors } from './selectors.ts';
export type { Selectors } from './selectors.ts';
export async function runAccessibilityAudit(
  target: Page | Locator,
  options?: AccessibilityAuditOptions
): Promise<AccessibilityAuditResult> {
  const { runAccessibilityAudit: run } = await import('./audits/a11y.ts');
  return run(target, options);
}

export async function runPerformanceBudget(
  page: Page,
  budget: PerformanceBudget
): Promise<PerformanceBudgetResult> {
  const { runPerformanceBudget: run } = await import('./audits/perf.ts');
  return run(page, budget);
}

export async function runSecurityAudit(
  page: Page,
  options?: SecurityAuditOptions
): Promise<SecurityAuditResult> {
  const { runSecurityAudit: run } = await import('./audits/security.ts');
  return run(page, options);
}
export type {
  A11yImpact,
  A11yStandard,
  A11yViolation,
  AccessibilityAuditOptions,
  AccessibilityAuditResult,
  AddCookieInput,
  AddLocatorHandlerOptions,
  AddScriptTagOptions,
  AddStyleTagOptions,
  APIRequest,
  APIRequestContext,
  APIRequestNewContextOptions,
  APIRequestOptions,
  APIResponse,
  AriaRole,
  AriaSnapshotOptions,
  AuditConfig,
  BindingSource,
  Browser,
  BrowserChannel,
  BrowserContext,
  BrowserTracingOptions,
  BuiltinFixtures,
  ByRoleOptions,
  CaptureGitInfoConfig,
  CDPSession,
  ClickOptions,
  HoverOptions,
  PressOptions,
  TapOptions,
  KeyModifier,
  Clock,
  ConsoleMessage,
  Cookie,
  Dialog,
  Download,
  DialogType,
  ElementHandle,
  ElementState,
  ExposeBindingOptions,
  FileChooser,
  Frame,
  FrameLocator,
  Geolocation,
  HttpCredentials,
  JSHandle,
  LaunchOptions,
  Locator,
  LocatorWaitForOptions,
  MockMode,
  MockOptions,
  NewContextOptions,
  Page,
  PdfMargin,
  PdfOptions,
  PerformanceBudget,
  PerformanceBudgetBreach,
  PerformanceBudgetResult,
  PerformanceMetrics,
  PlaywrightFixture,
  PlayRightConfig,
  PlayRightProject,
  PlayRightUseOptions,
  PlayRightWebServer,
  PreserveOutputMode,
  ProxySettings,
  RecordHarOptions,
  RecordVideoOptions,
  ReporterDescription,
  ReporterName,
  ReportSlowTestsConfig,
  Request,
  Response,
  Route,
  RouteFromHAROptions,
  ScreenshotClip,
  ScreenshotOptions,
  SecurityAuditOptions,
  SecurityAuditResult,
  SecurityFinding,
  SecuritySeverity,
  StorageState,
  StorageStateIndexedDB,
  StorageStateIndexedDBIndex,
  StorageStateIndexedDBRecord,
  StorageStateIndexedDBStore,
  StorageStateOptions,
  StorageStateOrigin,
  TestInfo,
  Touchscreen,
  TraceMode,
  TraceOptions,
  Tracing,
  TracingGroupOptions,
  TracingStartChunkOptions,
  TracingStartOptions,
  TracingStopOptions,
  Video,
  VideoMode,
  VideoOptions,
  ViewportSize,
  VisualDiffOptions,
  WaitForEventOptions,
  WaitForFunctionOptions,
  WaitForSelectorOptions,
  WebSocketRoute,
  Worker,
  WorkerInfo,
} from './types.ts';

const DEVICE_PRESETS: Record<string, PlayRightUseOptions> = {
  'Desktop Chrome': { engine: 'chromium', viewport: { width: 1280, height: 720 } },
  'Desktop Edge': { engine: 'chromium', viewport: { width: 1280, height: 720 } },
  'Desktop Firefox': { engine: 'chromium', viewport: { width: 1280, height: 720 } },
  'Desktop Safari': { engine: 'webkit', viewport: { width: 1280, height: 720 } },
  'Mobile Chrome': { engine: 'chromium', viewport: { width: 412, height: 915 }, deviceScaleFactor: 2 },
  'Mobile Safari': { engine: 'webkit', viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 },
  'Pixel 5': { engine: 'chromium', viewport: { width: 393, height: 851 }, deviceScaleFactor: 2 },
  'Pixel 7': { engine: 'chromium', viewport: { width: 412, height: 915 }, deviceScaleFactor: 2 },
  'iPhone 13': { engine: 'webkit', viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 },
  'iPhone 14': { engine: 'webkit', viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 },
  'iPhone 15': { engine: 'webkit', viewport: { width: 393, height: 852 }, deviceScaleFactor: 2 },
  'iPad Pro 11': { engine: 'webkit', viewport: { width: 834, height: 1194 }, deviceScaleFactor: 2 },
};

export const devices: Record<string, PlayRightUseOptions> = new Proxy(DEVICE_PRESETS, {
  get(target, prop) {
    if (typeof prop !== 'string') return undefined;
    if (prop in target) return target[prop];
    const isApple = /safari|iphone|ipad/i.test(prop);
    return {
      engine: isApple ? 'webkit' : 'chromium',
      viewport: /mobile|iphone|pixel|galaxy/i.test(prop)
        ? { width: 390, height: 844 }
        : { width: 1280, height: 720 },
    } satisfies PlayRightUseOptions;
  },
});

export function defineConfig(config: PlayRightConfig): PlayRightConfig {
  return config;
}
