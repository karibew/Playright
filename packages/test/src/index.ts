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
import { TimeoutError } from './ipc.ts';

export const request: APIRequest = {
  newContext: createStandaloneRequestContext,
};

/** Playwright-compatible `TimeoutError` class (`import { errors } from '@playwright/test'`). */
export { TimeoutError };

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
  ActionPosition,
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
  CheckOptions,
  ClickOptions,
  DragToOptions,
  FillOptions,
  HoverOptions,
  PressOptions,
  SelectOptionOptions,
  SetInputFilesOptions,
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
  'Desktop Chrome': {
    userAgent:
      'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.7103.25 Safari/537.36',
    viewport: { width: 1280, height: 720 },
    deviceScaleFactor: 1,
    isMobile: false,
    hasTouch: false,
    defaultBrowserType: 'chromium',
  },
  'Desktop Edge': {
    userAgent:
      'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.7103.25 Safari/537.36 Edg/136.0.7103.25',
    viewport: { width: 1280, height: 720 },
    deviceScaleFactor: 1,
    isMobile: false,
    hasTouch: false,
    defaultBrowserType: 'chromium',
  },
  'Desktop Firefox': {
    userAgent:
      'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:138.0) Gecko/20100101 Firefox/138.0',
    viewport: { width: 1280, height: 720 },
    deviceScaleFactor: 1,
    isMobile: false,
    hasTouch: false,
    defaultBrowserType: 'firefox',
  },
  'Desktop Safari': {
    userAgent:
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Safari/605.1.15',
    viewport: { width: 1280, height: 720 },
    deviceScaleFactor: 1,
    isMobile: false,
    hasTouch: false,
    defaultBrowserType: 'webkit',
  },
  'Mobile Chrome': {
    userAgent:
      'Mozilla/5.0 (Linux; Android 11; Pixel 5) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.7103.25 Mobile Safari/537.36',
    viewport: { width: 412, height: 915 },
    deviceScaleFactor: 2.625,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'chromium',
  },
  'Mobile Safari': {
    userAgent:
      'Mozilla/5.0 (iPhone; CPU iPhone OS 15_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 390, height: 664 },
    deviceScaleFactor: 3,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
  'Pixel 5': {
    userAgent:
      'Mozilla/5.0 (Linux; Android 11; Pixel 5) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.7103.25 Mobile Safari/537.36',
    viewport: { width: 393, height: 727 },
    deviceScaleFactor: 2.75,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'chromium',
  },
  'Pixel 7': {
    userAgent:
      'Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.7103.25 Mobile Safari/537.36',
    viewport: { width: 412, height: 839 },
    deviceScaleFactor: 2.625,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'chromium',
  },
  'iPhone 13': {
    userAgent:
      'Mozilla/5.0 (iPhone; CPU iPhone OS 15_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 390, height: 664 },
    deviceScaleFactor: 3,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
  'iPhone 14': {
    userAgent:
      'Mozilla/5.0 (iPhone; CPU iPhone OS 16_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 390, height: 664 },
    deviceScaleFactor: 3,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
  'iPhone 15': {
    userAgent:
      'Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 393, height: 659 },
    deviceScaleFactor: 3,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
  'iPad (gen 7)': {
    userAgent:
      'Mozilla/5.0 (iPad; CPU OS 12_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 810, height: 1080 },
    deviceScaleFactor: 2,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
  'iPad Pro 11': {
    userAgent:
      'Mozilla/5.0 (iPad; CPU OS 12_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.4 Mobile/15E148 Safari/604.1',
    viewport: { width: 834, height: 1194 },
    deviceScaleFactor: 2,
    isMobile: true,
    hasTouch: true,
    defaultBrowserType: 'webkit',
  },
};

export const devices: Record<string, PlayRightUseOptions> = new Proxy(DEVICE_PRESETS, {
  get(target, prop) {
    if (typeof prop !== 'string') return undefined;
    if (prop === 'then' || prop === '__esModule') return undefined;
    if (Object.prototype.hasOwnProperty.call(target, prop)) {
      const preset = target[prop];
      return {
        ...preset,
        ...(preset.viewport ? { viewport: { ...preset.viewport } } : {}),
      };
    }
    if (prop in target) return target[prop];
    const isApple = /safari|iphone|ipad/i.test(prop);
    const isFirefox = /firefox/i.test(prop);
    const isMobile = /mobile|iphone|pixel|galaxy/i.test(prop);
    const isTablet = /ipad|tablet/i.test(prop);
    return {
      defaultBrowserType: isFirefox ? 'firefox' : isApple ? 'webkit' : 'chromium',
      viewport: isMobile
        ? { width: 390, height: 844 }
        : isTablet
          ? { width: 810, height: 1080 }
          : { width: 1280, height: 720 },
      deviceScaleFactor: isMobile || isTablet ? 2 : 1,
      isMobile: isMobile || isTablet,
      hasTouch: isMobile || isTablet,
    } satisfies PlayRightUseOptions;
  },
});

export function defineConfig(config: PlayRightConfig): PlayRightConfig {
  return config;
}
