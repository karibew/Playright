import type { APIRequest, PlayRightConfig, PlayRightUseOptions } from './types.ts';
import { createStandaloneRequestContext } from './page.ts';

export const request: APIRequest = {
  newContext: createStandaloneRequestContext,
};

export { expect, mergeExpects } from './expect.ts';
export type {
  CustomMatcher,
  CustomMatchers,
  ExpectFn,
  ExpectMatcherState,
  ExpectMatcherUtils,
  MatcherReturnType,
} from './expect.ts';
export { test, mergeTests } from './runner.ts';
export type { TestType } from './runner.ts';
export { selectors } from './selectors.ts';
export type { Selectors } from './selectors.ts';
export {
  runAccessibilityAudit,
  runPerformanceBudget,
  runSecurityAudit,
} from './audits/index.ts';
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
