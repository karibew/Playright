export type EngineName = 'chromium' | 'webkit' | 'ios-safari';

export type AriaRole =
  | 'alert'
  | 'alertdialog'
  | 'application'
  | 'article'
  | 'banner'
  | 'blockquote'
  | 'button'
  | 'caption'
  | 'cell'
  | 'checkbox'
  | 'code'
  | 'columnheader'
  | 'combobox'
  | 'complementary'
  | 'contentinfo'
  | 'definition'
  | 'deletion'
  | 'dialog'
  | 'directory'
  | 'document'
  | 'emphasis'
  | 'feed'
  | 'figure'
  | 'form'
  | 'generic'
  | 'grid'
  | 'gridcell'
  | 'group'
  | 'heading'
  | 'img'
  | 'insertion'
  | 'link'
  | 'list'
  | 'listbox'
  | 'listitem'
  | 'log'
  | 'main'
  | 'marquee'
  | 'math'
  | 'menu'
  | 'menubar'
  | 'menuitem'
  | 'menuitemcheckbox'
  | 'menuitemradio'
  | 'meter'
  | 'navigation'
  | 'none'
  | 'note'
  | 'option'
  | 'paragraph'
  | 'presentation'
  | 'progressbar'
  | 'radio'
  | 'radiogroup'
  | 'region'
  | 'row'
  | 'rowgroup'
  | 'rowheader'
  | 'scrollbar'
  | 'search'
  | 'searchbox'
  | 'separator'
  | 'slider'
  | 'spinbutton'
  | 'status'
  | 'strong'
  | 'subscript'
  | 'superscript'
  | 'switch'
  | 'tab'
  | 'table'
  | 'tablist'
  | 'tabpanel'
  | 'term'
  | 'textbox'
  | 'time'
  | 'timer'
  | 'toolbar'
  | 'tooltip'
  | 'tree'
  | 'treegrid'
  | 'treeitem'
  | (string & {});

export type StringMatcherPayload =
  | { match_kind: 'exact'; value: string }
  | { match_kind: 'substring'; value: string }
  | { match_kind: 'regex'; source: string; flags: string };

export type LocatorStepPayload =
  | { kind: 'css'; selector: string }
  | { kind: 'x_path'; expression: string }
  | {
      kind: 'role';
      role: string;
      name?: StringMatcherPayload;
      exact?: boolean;
      checked?: boolean;
      disabled?: boolean;
      level?: number;
      pressed?: boolean;
      expanded?: boolean;
      selected?: boolean;
      include_hidden?: boolean;
    }
  | { kind: 'text'; matcher: StringMatcherPayload; exact?: boolean }
  | { kind: 'label'; matcher: StringMatcherPayload; exact?: boolean }
  | { kind: 'placeholder'; matcher: StringMatcherPayload; exact?: boolean }
  | { kind: 'alt_text'; matcher: StringMatcherPayload; exact?: boolean }
  | { kind: 'title'; matcher: StringMatcherPayload; exact?: boolean }
  | { kind: 'test_id'; matcher: StringMatcherPayload; attribute?: string }
  | {
      kind: 'filter';
      has_text?: StringMatcherPayload;
      has_not_text?: StringMatcherPayload;
      has?: LocatorChainPayload;
      has_not?: LocatorChainPayload;
      visible?: boolean;
    }
  | { kind: 'and'; other: LocatorChainPayload }
  | { kind: 'or'; other: LocatorChainPayload }
  | { kind: 'nth'; index: number }
  | { kind: 'enter_frame' };

export interface LocatorChainPayload {
  steps: LocatorStepPayload[];
}

export type BrowserChannel =
  | 'chrome'
  | 'chrome-beta'
  | 'chrome-dev'
  | 'chrome-canary'
  | 'msedge'
  | 'msedge-beta'
  | 'msedge-dev'
  | 'msedge-canary'
  | 'chromium'
  | 'chromium-headless-shell';

export interface ClientCertificate {
  /** Exact `https:` origin for which this certificate is valid (e.g. `'https://example.com'`). */
  origin: string;
  /** Path to the file with the certificate in PEM format. */
  certPath?: string;
  /** Direct value of the certificate in PEM format. */
  cert?: BinaryBuffer;
  /** Path to the file with the private key in PEM format. */
  keyPath?: string;
  /** Direct value of the private key in PEM format. */
  key?: BinaryBuffer;
  /** Path to the PFX or PKCS12 encoded private key and certificate chain. */
  pfxPath?: string;
  /** Direct value of the PFX or PKCS12 encoded private key and certificate chain. */
  pfx?: BinaryBuffer;
  /** Passphrase for the private key (PEM or PFX). */
  passphrase?: string;
}

export interface ProxySettings {
  server: string;
  bypass?: string;
  username?: string;
  password?: string;
}

export interface LaunchOptions {
  /** Slows down PlayRight operations by the specified amount of milliseconds. */
  slowMo?: number;
  /** Additional arguments to pass to the browser instance. */
  args?: string[];
  /** Path to a browser executable to run instead of the bundled one. */
  executablePath?: string;
  /** Browser distribution channel (e.g. `'chrome'`, `'msedge'`). */
  channel?: BrowserChannel | (string & {});
  /** Whether to run browser in headless mode. Defaults to `true`. */
  headless?: boolean;
  /** Whether to auto-open a DevTools panel for each tab (implies `headless: false`). */
  devtools?: boolean;
  /** Specify environment variables that will be visible to the browser. */
  env?: Record<string, string | number | boolean>;
  /** Maximum time in milliseconds to wait for the browser instance to start. */
  timeout?: number;
  /** If `true`, do not pass default arguments; if `string[]`, filter out matching default arguments. */
  ignoreDefaultArgs?: boolean | string[];
  /** Network proxy settings. */
  proxy?: ProxySettings;
}

/** Options for `browserType.launchPersistentContext(userDataDir, options?)`. */
export interface LaunchPersistentContextOptions extends LaunchOptions {
  viewport?: { width: number; height: number } | null;
  deviceScaleFactor?: number;
  colorScheme?: 'light' | 'dark' | 'no-preference';
  reducedMotion?: 'reduce' | 'no-preference';
  forcedColors?: 'active' | 'none';
  contrast?: 'no-preference' | 'more';
  locale?: string;
  timezoneId?: string;
  offline?: boolean;
  geolocation?: Geolocation;
  userAgent?: string;
  isMobile?: boolean;
  hasTouch?: boolean;
  httpCredentials?: HttpCredentials;
  javaScriptEnabled?: boolean;
  permissions?: string[];
  acceptDownloads?: boolean;
  extraHTTPHeaders?: Record<string, string>;
  ignoreHTTPSErrors?: boolean;
  baseURL?: string;
  recordVideo?: RecordVideoOptions;
  recordHar?: RecordHarOptions;
  actionTimeout?: number;
  navigationTimeout?: number;
}

/** Options for `browserType.launchServer(options?)`. */
export interface LaunchServerOptions {
  /** Whether to run browser in headless mode. Defaults to `true`. */
  headless?: boolean;
  /** Browser distribution channel (e.g. `'chrome'`, `'msedge'`). */
  channel?: BrowserChannel | (string & {});
  /** Path to a browser executable to run instead of the bundled one. */
  executablePath?: string;
  /** Additional arguments to pass to the browser instance. */
  args?: string[];
  /** Whether to auto-open a DevTools panel for each tab (implies `headless: false`). */
  devtools?: boolean;
  /** Specify environment variables that will be visible to the browser. */
  env?: Record<string, string | number | boolean>;
  /** Maximum time in milliseconds to wait for the browser server to start. */
  timeout?: number;
  /** If `true`, do not pass default arguments; if `string[]`, filter out matching default arguments. */
  ignoreDefaultArgs?: boolean | string[];
  /** Network proxy settings. */
  proxy?: ProxySettings;
  /** Host to bind the TCP server to. Defaults to `'127.0.0.1'`. */
  host?: string;
  /** Port to bind the TCP server to. Defaults to `0` (ephemeral port). */
  port?: number;
  /** Custom URL path/token for `wsEndpoint()`. Defaults to a random 256-bit hex path. */
  wsPath?: string;
}

/** Options for `browserType.connect(wsEndpoint, options?)`. */
export interface ConnectOptions {
  /** Additional HTTP headers (e.g. `Authorization: Bearer <token>` or `x-playright-token`). */
  headers?: Record<string, string>;
  /** Slows down PlayRight operations by the specified amount of milliseconds. */
  slowMo?: number;
  /** Maximum time in milliseconds to wait for the connection to be established. */
  timeout?: number;
}

/** Options for `browserType.connectOverCDP(endpointURL, options?)`. */
export interface ConnectOverCDPOptions {
  /** CDP HTTP endpoint or WebSocket URL when using the single-object overload. */
  endpointURL?: string;
  /** Additional HTTP headers sent with `/json/version` discovery and the WebSocket upgrade. */
  headers?: Record<string, string>;
  /** Slows down PlayRight operations by the specified amount of milliseconds. */
  slowMo?: number;
  /** Maximum time in milliseconds to wait for the CDP connection to be established. */
  timeout?: number;
  /** Playwright compatibility hint indicating whether the CDP endpoint is local. */
  isLocal?: boolean;
}

export interface BrowserTracingOptions {
  /** Path to write the JSON trace file to when `stopTracing()` is called. */
  path?: string;
  /** Whether to capture screenshots in the trace. */
  screenshots?: boolean;
  /** Custom Chromium tracing categories to record. */
  categories?: string[];
}

export interface PlayRightUseOptions {
  baseURL?: string;
  engine?: EngineName;
  /** Default browser type from Playwright `devices[...]` presets (`'chromium'`, `'webkit'`, or `'firefox'`). */
  defaultBrowserType?: 'chromium' | 'webkit' | 'firefox';
  /** Browser distribution channel (e.g. `'chrome'`, `'chrome-beta'`, `'msedge'`). */
  channel?: BrowserChannel | (string & {});
  /** Whether to run browser in headless mode. */
  headless?: boolean;
  /** Browser launch options (`slowMo`, `args`, `executablePath`, `channel`, `headless`, `devtools`, `env`, `timeout`, `ignoreDefaultArgs`, `proxy`). */
  launchOptions?: LaunchOptions;
  as?: string;
  viewport?: { width: number; height: number } | null;
  deviceScaleFactor?: number;
  locale?: string;
  timezoneId?: string;
  colorScheme?: 'light' | 'dark' | 'no-preference';
  reducedMotion?: 'reduce' | 'no-preference';
  forcedColors?: 'active' | 'none';
  contrast?: 'no-preference' | 'more';
  /** Whether or not to enable JavaScript in the context (defaults to `true`). */
  javaScriptEnabled?: boolean;
  extraHTTPHeaders?: Record<string, string>;
  /** Emulates network being offline (Chromium only). */
  offline?: boolean;
  /** Initial geolocation override for the context (Chromium only). */
  geolocation?: Geolocation;
  /** Custom user agent string for the context (Chromium only). */
  userAgent?: string;
  /** Whether the `meta viewport` tag is taken into account (Chromium only). */
  isMobile?: boolean;
  /** Whether the viewport supports touch events (Chromium only). */
  hasTouch?: boolean;
  /** Credentials for HTTP Basic/Digest authentication. */
  httpCredentials?: HttpCredentials;
  /** Permissions to grant to all pages in this context. */
  permissions?: string[];
  /** Whether to automatically download all attachments (defaults to `true`). */
  acceptDownloads?: boolean;
  /** Network proxy settings for this context (Chromium only). */
  proxy?: ProxySettings;
  /** Custom attribute name used by `getByTestId()` (defaults to `'data-testid'`). */
  testIdAttribute?: string;
  /** Whether to ignore HTTPS errors when sending network requests (defaults to `false`). */
  ignoreHTTPSErrors?: boolean;
  /** Toggles bypassing page's Content-Security-Policy (Chromium only; WebKit rejects with `UnsupportedByEngine`). */
  bypassCSP?: boolean;
  /** Whether to allow sites to register Service workers (`'allow'` default, or `'block'`). */
  serviceWorkers?: 'allow' | 'block';
  /** If set to `true`, enables strict selectors mode for this context. */
  strictSelectors?: boolean;
  /** TLS client certificates for `request.newContext` / `request` fixture; non-empty values on browser contexts reject with `UnsupportedByEngine`. */
  clientCertificates?: ClientCertificate[];
  actionTimeout?: number;
  navigationTimeout?: number;
  storageState?: string | StorageState;
  /** Record a HAR archive of network traffic for the context. */
  recordHar?: RecordHarOptions;
  /**
   * What navigations and actions wait for.
   * - Unset or `'navigation'`: as Playwright. `goto` / `reload` / `goBack` / `goForward` wait for
   *   the load event; `locator.click()` (a single click) and `locator.press()` wait for the
   *   navigation they started to commit, and nothing else (a navigation the page starts later
   *   is left to the next auto-waiting step). Other actions do not wait.
   * - `'smart'`: after navigations, clicks, presses and drags, also wait for the network and
   *   the DOM to go quiet (PlayRight 0.3.5 and earlier). `'load'` behaves the same.
   * - `'none'`: actions do not wait at all; navigations use the smart settle.
   */
  settleMode?: 'navigation' | 'smart' | 'load' | 'none';
  screenshot?: 'off' | 'on' | 'only-on-failure';
  snapshotDir?: string;
  /** Whether to record a Playwright-compatible trace (`trace.zip`) for each test. */
  trace?: TraceOptions;
  /** Whether to record video for each test. */
  video?: VideoOptions;
  /** Built-in quality gates run automatically at the end of passing tests (or via `--audit`). */
  audit?: AuditConfig;
  /** Deterministic network mock vault (`record`, `replay`, `auto`, `off`, or detailed options). */
  mock?: MockMode | MockOptions;
}

export type MockMode = 'record' | 'replay' | 'auto' | 'off';

export interface MockOptions {
  /** Vault behavior: `record`, `replay`, `auto` (replay if present else record), or `off`. */
  mode: MockMode;
  /** Directory storing `.mock.json` vaults (default: `.playright/mocks`). */
  dir?: string;
  /** Optional URL glob or RegExp to scope interception (default: all URLs). */
  url?: string | RegExp;
  /** Intercept only API calls (`fetch`/`xhr`, default) or `'all'` resource types. */
  filter?: 'api' | 'all';
  /** In replay mode, return 502 on unmatched requests (default: `true`) vs passing through. */
  strict?: boolean;
  /** Additional query parameters to ignore when computing canonical request keys. */
  ignoreQueryParams?: string[];
  /** Additional JSON body field names to treat as volatile when hashing request bodies. */
  ignoreBodyFields?: string[];
}

export type A11yImpact = 'minor' | 'moderate' | 'serious' | 'critical';

export type A11yStandard = 'wcag2a' | 'wcag2aa' | 'wcag21a' | 'wcag21aa' | 'wcag21aaa';

export interface AccessibilityAuditOptions {
  /** WCAG conformance level (default: `'wcag21aa'`). */
  standard?: A11yStandard;
  /** CSS selectors to scope the audit to. */
  include?: string[];
  /** CSS selectors to exclude from the audit. */
  exclude?: string[];
  /** Rule IDs to skip (e.g. `['color-contrast']`). */
  disableRules?: string[];
  /** Minimum violation impact to report (default: `'moderate'`). */
  minImpact?: A11yImpact;
  /** Maximum allowed violations before failing (default: `0`). */
  maxViolations?: number;
}

export interface A11yViolation {
  ruleId: string;
  impact: A11yImpact;
  wcag: string;
  message: string;
  selector: string;
  html: string;
  help: string;
}

export interface AccessibilityAuditResult {
  passed: boolean;
  standard: A11yStandard;
  checkedNodes: number;
  url: string;
  violations: A11yViolation[];
}

export interface PerformanceBudget {
  /** Largest Contentful Paint budget in milliseconds. */
  lcpMs?: number;
  /** Cumulative Layout Shift budget (unitless, e.g. `0.1`). */
  cls?: number;
  /** First Contentful Paint budget in milliseconds. */
  fcpMs?: number;
  /** Time to First Byte budget in milliseconds. */
  ttfbMs?: number;
  /** DOMContentLoaded event time budget in milliseconds. */
  domContentLoadedMs?: number;
  /** Window `load` event time budget in milliseconds. */
  loadMs?: number;
  /** Total document + resource transfer size budget in bytes. */
  totalTransferBytes?: number;
  /** Total script resource transfer size budget in bytes. */
  scriptBytes?: number;
  /** Maximum total network request count. */
  requestCount?: number;
  /** Maximum number of Long Tasks (> 50 ms). */
  longTaskCount?: number;
  /** Maximum JS heap usage in bytes (`performance.memory.usedJSHeapSize`, Chromium). */
  jsHeapBytes?: number;
}

export interface PerformanceMetrics {
  url: string;
  ttfbMs: number | null;
  fcpMs: number | null;
  lcpMs: number | null;
  cls: number | null;
  domContentLoadedMs: number | null;
  loadMs: number | null;
  totalTransferBytes: number;
  scriptBytes: number;
  requestCount: number;
  longTaskCount: number | null;
  jsHeapBytes: number | null;
}

export interface PerformanceBudgetBreach {
  metric: keyof PerformanceBudget;
  actual: number;
  budget: number;
  unit: string;
}

export interface PerformanceBudgetResult {
  passed: boolean;
  metrics: PerformanceMetrics;
  breaches: PerformanceBudgetBreach[];
}

export type SecuritySeverity = 'low' | 'medium' | 'high' | 'critical';

export interface SecurityAuditOptions {
  /** Minimum severity that causes the audit to fail (default: `'high'`). */
  failOnSeverity?: SecuritySeverity;
  /** Allow HTTP without HTTPS warnings on `localhost` / `127.0.0.1` (default: `true`). */
  allowHttpLocalhost?: boolean;
  /** Optional allowlist of external hostnames; if set, other third-party hosts are flagged. */
  allowedThirdPartyHosts?: string[];
  /** Check IDs to skip (e.g. `['inline-event-handlers']`). */
  disableChecks?: string[];
}

export interface SecurityFinding {
  ruleId: string;
  severity: SecuritySeverity;
  message: string;
  location: string;
  help: string;
}

export interface SecurityAuditResult {
  passed: boolean;
  url: string;
  findings: SecurityFinding[];
}

export interface AuditConfig {
  a11y?: boolean | AccessibilityAuditOptions;
  perf?: PerformanceBudget;
  security?: boolean | SecurityAuditOptions;
  /** `'fail'` (default) fails the test on breaches; `'warn'` records annotations without failing. */
  mode?: 'fail' | 'warn';
}

export type TraceMode =
  | 'off'
  | 'on'
  | 'retain-on-failure'
  | 'on-first-retry'
  | 'on-all-retries'
  | 'retain-on-first-failure';

export type TraceOptions =
  | TraceMode
  | {
      mode: TraceMode;
      screenshots?: boolean;
      snapshots?: boolean;
      sources?: boolean;
      attachments?: boolean;
    };

export interface TracingStartOptions {
  /** Optional trace name (used for default chunk naming). */
  name?: string;
  /** Trace name to be shown in the Trace Viewer. */
  title?: string;
  /** Whether to capture screenshots during tracing (used to build a timeline preview). */
  screenshots?: boolean;
  /** Whether to capture DOM snapshots and network activity during tracing. */
  snapshots?: boolean;
  /** Whether to include source files for trace actions. */
  sources?: boolean;
}

export interface TracingStartChunkOptions {
  /** Optional chunk name. */
  name?: string;
  /** Trace name to be shown in the Trace Viewer. */
  title?: string;
}

export interface TracingStopOptions {
  /** Export trace into the file with the given path. */
  path?: string;
}

export interface TracingGroupOptions {
  /** Specifies a custom location for the group to be shown in the trace viewer. */
  location?: {
    file: string;
    line?: number;
    column?: number;
  };
}

/** Target element bounding box captured in viewport CSS pixels for trace highlights. */
export interface TraceBoundingBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** API for collecting and saving Playwright-compatible traces (`context.tracing`). */
export interface Tracing {
  /** Start tracing. */
  start(options?: TracingStartOptions): Promise<void>;
  /** Start a new trace chunk. */
  startChunk(options?: TracingStartChunkOptions): Promise<void>;
  /** Stop the current trace chunk and optionally save it to `options.path`. */
  stopChunk(options?: TracingStopOptions): Promise<void>;
  /** Stop tracing and optionally save the trace archive to `options.path`. */
  stop(options?: TracingStopOptions): Promise<void>;
  /** Creates a new group within the trace, assigning any subsequent API calls to this group until `groupEnd()`. */
  group(name: string, options?: TracingGroupOptions): Promise<void>;
  /** Closes the last group created by `group()`. */
  groupEnd(): Promise<void>;
}

export type VideoMode =
  | 'off'
  | 'on'
  | 'retain-on-failure'
  | 'on-first-retry'
  | 'on-all-retries';

export type VideoOptions =
  | VideoMode
  | {
      mode: VideoMode;
      size?: { width: number; height: number };
    };

export interface RecordVideoOptions {
  /** Path to the directory to put videos into. */
  dir: string;
  /** Optional dimensions of the recorded videos. */
  size?: { width: number; height: number };
}

/** A video recording of a page (`page.video()`). */
export interface Video {
  /**
   * Returns the file system path this video is recorded to.
   * Waits for the video to be finalized after the page or context closes.
   */
  path(): Promise<string>;
  /**
   * Saves the video to a user-specified path, creating parent directories as needed.
   * Waits for the video to be finalized first.
   */
  saveAs(path: string): Promise<void>;
  /**
   * Deletes the video file. Waits for the video to be finalized first.
   */
  delete(): Promise<void>;
}

export interface Geolocation {
  latitude: number;
  longitude: number;
  accuracy?: number;
}

export interface HttpCredentials {
  username: string;
  password: string;
  origin?: string;
  send?: 'unauthorized' | 'always';
}

export interface PlayRightProject {
  name?: string;
  /** Directory with test files for this project, resolved relative to the config directory (overrides `config.testDir`). */
  testDir?: string;
  /** Directory for failure artifacts and `testInfo.outputDir` for this project (overrides `config.outputDir`). */
  outputDir?: string;
  /** Files this project runs (glob or RegExp against the absolute path). */
  testMatch?: string | RegExp | Array<string | RegExp>;
  /** Files this project skips; wins over `testMatch`. */
  testIgnore?: string | RegExp | Array<string | RegExp>;
  /** Projects that must run, and pass, before this one. */
  dependencies?: string[];
  /** Teardown project that runs after this setup project and all of its dependents finish. */
  teardown?: string;
  /** Maximum retry attempts for failed tests in this project (overrides `config.retries`). */
  retries?: number;
  /** Timeout for each test in milliseconds for this project (overrides `config.timeout`). */
  timeout?: number;
  /** Runs each test this many times (overrides the config's `repeatEach`). */
  repeatEach?: number;
  /** Filter tests to run by title (overrides the config's `grep`). */
  grep?: RegExp | RegExp[];
  /** Filter out tests matching this pattern (overrides the config's `grepInvert`). */
  grepInvert?: RegExp | RegExp[];
  /** Base directory for snapshot files for this project (overrides `config.snapshotDir`). */
  snapshotDir?: string;
  /** Template controlling where `testInfo.snapshotPath()` and visual snapshots are stored (overrides `config.snapshotPathTemplate`). */
  snapshotPathTemplate?: string;
  /** Run tests in files in parallel across workers (overrides `config.fullyParallel`). */
  fullyParallel?: boolean;
  use?: PlayRightUseOptions;
}

export type ReporterName =
  | 'terminal'
  | 'agent'
  | 'json'
  | 'junit'
  | 'list'
  | 'html'
  | 'line'
  | 'dot'
  | 'github'
  | 'blob'
  | 'null';

export type ReporterDescription =
  | ReporterName
  | [ReporterName, Record<string, unknown>?];

export interface ReportSlowTestsConfig {
  /** Maximum number of slow tests to report (`0` reports all; default `5`). */
  max?: number;
  /** Duration in milliseconds above which a test is considered slow (default `300_000`). */
  threshold?: number;
}

export interface CaptureGitInfoConfig {
  /** Capture git commit info into `config.metadata['gitCommit']` (defaults to `true` on CI, `false` locally). */
  commit?: boolean;
  /** Capture git diff into `config.metadata['gitDiff']` (defaults to `false`). */
  diff?: boolean;
}

export type PreserveOutputMode = 'always' | 'never' | 'failures-only';

export interface PlayRightWebServer {
  command: string;
  /** A loopback URL with port 0 asks the daemon to allocate PORT for this command. */
  url?: string;
  port?: number;
  cwd?: string;
  /** Overrides inherited environment variables for this server only. */
  env?: Record<string, string>;
  /** Accept a user-started listener at a fixed URL (default true). */
  reuseExistingServer?: boolean;
  timeout?: number;
  stdout?: 'pipe' | 'ignore';
  stderr?: 'pipe' | 'ignore';
  wait?: {
    stdout?: RegExp;
    stderr?: RegExp;
  };
}

export interface PlayRightConfig {
  testDir?: string;
  testMatch?: string | RegExp | Array<string | RegExp>;
  testIgnore?: string | RegExp | Array<string | RegExp>;
  /** Filter tests to run by title; `--grep` overrides it. */
  grep?: RegExp | RegExp[];
  /** Filter out tests matching this pattern; `--grep-invert` overrides it. */
  grepInvert?: RegExp | RegExp[];
  /** Module(s) whose default export runs once before all tests (may return a teardown function). */
  globalSetup?: string | string[];
  /** Module(s) whose default export runs once after all tests. */
  globalTeardown?: string | string[];
  /** Directory for failure artifacts (default: `test-results`). */
  outputDir?: string;
  /** Base directory for snapshot files (used by `{snapshotDir}` in `snapshotPathTemplate`). */
  snapshotDir?: string;
  /** Template controlling where `testInfo.snapshotPath()` and visual snapshots are stored. */
  snapshotPathTemplate?: string;
  /** Whether to preserve test output directories in `outputDir` (`'always'` | `'never'` | `'failures-only'`; default `'always'`). */
  preserveOutput?: PreserveOutputMode;
  /** Arbitrary metadata attached to the test config and included in the JSON report. */
  metadata?: Record<string, unknown>;
  /** Capture git commit and/or diff information into `config.metadata`. */
  captureGitInfo?: CaptureGitInfoConfig;
  /** Path to a custom `tsconfig.json` used for TypeScript path mapping (`baseUrl`, `paths`). */
  tsconfig?: string;
  timeout?: number;
  /** Maximum time in milliseconds for the whole test suite (`0` disables). */
  globalTimeout?: number;
  /** Stop after this many test failures (`0` disables). */
  maxFailures?: number;
  expect?: {
    timeout?: number;
    /** Defaults for `expect(fn).toPass()`. */
    toPass?: {
      timeout?: number;
      intervals?: number[];
    };
    toMatchScreenshot?: {
      threshold?: number;
      maxDiffPixels?: number;
      maxDiffPixelRatio?: number;
    };
  };
  workers?: number | string;
  retries?: number;
  /** Runs each test this many times (default 1); `--repeat-each` overrides it. */
  repeatEach?: number;
  /** Shard tests and execute only the selected shard (1-based, e.g. `{ current: 1, total: 3 }`); `--shard` overrides it. */
  shard?: {
    total: number;
    current: number;
  } | null;
  fullyParallel?: boolean;
  forbidOnly?: boolean;
  reporter?: ReporterName | ReporterDescription[];
  /** Report tests slower than `threshold` ms (default `{ max: 5, threshold: 300_000 }`; `null` disables). */
  reportSlowTests?: ReportSlowTestsConfig | null;
  webServer?: PlayRightWebServer | PlayRightWebServer[];
  use?: PlayRightUseOptions;
  projects?: PlayRightProject[];
}

export interface ByRoleOptions {
  name?: string | RegExp;
  exact?: boolean;
  checked?: boolean;
  disabled?: boolean;
  expanded?: boolean;
  /** Also match elements outside the accessibility tree (`display: none`, `aria-hidden`…). */
  includeHidden?: boolean;
  level?: number;
  pressed?: boolean;
  selected?: boolean;
}

export interface TimeoutOption {
  timeout?: number;
}

export interface AriaSnapshotOptions extends TimeoutOption {
  /** Snapshot filename (e.g. `'menu.aria.yml'`). Omit to auto-generate `<test>-<n>.aria.yml`. */
  name?: string;
}

export interface ForceTimeoutOptions extends TimeoutOption {
  force?: boolean;
}

export interface LocatorWaitForOptions extends TimeoutOption {
  state?: 'attached' | 'detached' | 'visible' | 'hidden';
}

export interface WaitForFunctionOptions {
  /**
   * `'raf'` (default) polls on animation-frame cadence; a positive number polls every N ms.
   */
  polling?: 'raf' | number;
  /** Maximum time in milliseconds (defaults to the page action timeout; `0` disables). */
  timeout?: number;
}

export interface WaitForSelectorOptions extends TimeoutOption {
  state?: 'attached' | 'detached' | 'visible' | 'hidden';
  strict?: boolean;
}

export type ElementState = 'visible' | 'hidden' | 'stable' | 'enabled' | 'disabled' | 'editable';

/** A handle to an in-page JavaScript object or primitive value. */
export interface JSHandle<T = unknown> {
  /** Returns a JSON representation of the resolved value. */
  jsonValue(): Promise<T>;
  /** Releases the handle. */
  dispose(): Promise<void>;
  /** Evaluates `fn(value, arg)` in the page with this handle's value as the first argument. */
  evaluate<R, Arg = unknown>(
    fn: ((value: T, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  /** Evaluates `fn(value, arg)` in the page and returns the result as a `JSHandle`. */
  evaluateHandle<R, Arg = unknown>(
    fn: ((value: T, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>>;
  /** Returns a single property of the handled object as a new handle. */
  getProperty(propertyName: string): Promise<JSHandle<unknown>>;
  /** Returns a map of own enumerable properties of the handled object. */
  getProperties(): Promise<PropertyMap<string, JSHandle<unknown>>>;
  /** Returns an `ElementHandle` if this handle points to a DOM Element, otherwise `null`. */
  asElement(): ElementHandle | null;
  /** Returns a string representation of the handle. */
  toString(): string;
}

/** A handle to an in-page DOM element. */
export interface ElementHandle<T = any> extends JSHandle<T> {
  $(selector: string, options?: { strict?: boolean }): Promise<ElementHandle | null>;
  $$(selector: string): Promise<ElementHandle[]>;
  $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  waitForSelector(selector: string, options?: WaitForSelectorOptions): Promise<ElementHandle | null>;
  click(options?: ClickOptions): Promise<void>;
  dblclick(options?: ClickOptions): Promise<void>;
  fill(value: string, options?: TimeoutOption): Promise<void>;
  type(text: string, options?: { delay?: number; timeout?: number }): Promise<void>;
  press(key: string, options?: PressOptions): Promise<void>;
  hover(options?: HoverOptions): Promise<void>;
  focus(): Promise<void>;
  blur(): Promise<void>;
  check(options?: ForceTimeoutOptions): Promise<void>;
  uncheck(options?: ForceTimeoutOptions): Promise<void>;
  selectOption(
    values:
      | string
      | string[]
      | ElementHandle
      | ElementHandle[]
      | SelectOptionInput
      | SelectOptionInput[],
    options?: TimeoutOption
  ): Promise<string[]>;
  setInputFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    options?: TimeoutOption
  ): Promise<void>;
  scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void>;
  boundingBox(): Promise<{ x: number; y: number; width: number; height: number } | null>;
  screenshot(options?: ScreenshotOptions): Promise<Uint8Array>;
  textContent(): Promise<string | null>;
  innerText(): Promise<string>;
  innerHTML(): Promise<string>;
  getAttribute(name: string): Promise<string | null>;
  inputValue(options?: TimeoutOption): Promise<string>;
  isVisible(): Promise<boolean>;
  isHidden(): Promise<boolean>;
  isEnabled(): Promise<boolean>;
  isDisabled(): Promise<boolean>;
  isChecked(): Promise<boolean>;
  isEditable(): Promise<boolean>;
  waitForElementState(state: ElementState, options?: TimeoutOption): Promise<void>;
  contentFrame(): Promise<Frame | null>;
  ownerFrame(): Promise<Frame | null>;
}

/** Keys held during a click or hover; `ControlOrMeta` is Meta on macOS, Control elsewhere. */
export type KeyModifier = 'Alt' | 'Control' | 'ControlOrMeta' | 'Meta' | 'Shift';

export interface ActionPosition {
  x: number;
  y: number;
}

export interface ClickOptions extends ForceTimeoutOptions {
  button?: 'left' | 'right' | 'middle';
  clickCount?: number;
  /** Time to wait between `mousedown` and `mouseup` in milliseconds. Defaults to 0. */
  delay?: number;
  modifiers?: KeyModifier[];
  /** Return right after the click, without waiting for a navigation it starts. */
  noWaitAfter?: boolean;
  /** Offset relative to the top-left corner of the element's padding box. */
  position?: ActionPosition;
  /** Perform actionability checks without actually clicking. */
  trial?: boolean;
}

export interface FillOptions extends ForceTimeoutOptions {
  /** @deprecated No-op matching Playwright's deprecated `noWaitAfter` option. */
  noWaitAfter?: boolean;
}

export interface SelectOptionOptions extends ForceTimeoutOptions {
  /** @deprecated No-op matching Playwright's deprecated `noWaitAfter` option. */
  noWaitAfter?: boolean;
}

export interface SetInputFilesOptions extends TimeoutOption {
  /** @deprecated No-op matching Playwright's deprecated `noWaitAfter` option. */
  noWaitAfter?: boolean;
}

export interface DragToOptions extends ForceTimeoutOptions {
  /** @deprecated No-op matching Playwright's deprecated `noWaitAfter` option. */
  noWaitAfter?: boolean;
  /** Clicks on the source element at this point relative to its top-left padding box corner. */
  sourcePosition?: ActionPosition;
  /** Drops on the target element at this point relative to its top-left padding box corner. */
  targetPosition?: ActionPosition;
  /** When set, performs actionability checks without actually dragging. */
  trial?: boolean;
}

export interface PressOptions extends TimeoutOption {
  /** Return right after the key, without waiting for a navigation it starts. */
  noWaitAfter?: boolean;
}

export interface HoverOptions extends ForceTimeoutOptions {
  modifiers?: KeyModifier[];
  noWaitAfter?: boolean;
  position?: ActionPosition;
  trial?: boolean;
}

export interface CheckOptions extends ForceTimeoutOptions {
  noWaitAfter?: boolean;
  position?: ActionPosition;
  trial?: boolean;
}

export interface TapOptions extends ForceTimeoutOptions {
  modifiers?: KeyModifier[];
  /** Return right after the tap, without waiting for a navigation it starts. */
  noWaitAfter?: boolean;
  position?: ActionPosition;
  /** Perform actionability checks without actually dispatching touch events. */
  trial?: boolean;
}

export interface ScreenshotClip {
  /** x-coordinate of top-left corner of clip area (CSS pixels). */
  x: number;
  /** y-coordinate of top-left corner of clip area (CSS pixels). */
  y: number;
  /** width of clipping area (CSS pixels). */
  width: number;
  /** height of clipping area (CSS pixels). */
  height: number;
}

export interface ScreenshotOptions {
  /** File path to save the image to. Type is inferred from extension (`.jpg`/`.jpeg` -> `'jpeg'`, otherwise `'png'`) unless `type` is set. */
  path?: string;
  /** Specify screenshot type, defaults to `'png'`. */
  type?: 'png' | 'jpeg';
  /** The quality of the image, between 0-100. Not applicable to `'png'` images. */
  quality?: number;
  /** When true, takes a screenshot of the full scrollable page instead of the currently visible viewport. Defaults to `false`. */
  fullPage?: boolean;
  /** An object which specifies clipping of the resulting image. */
  clip?: ScreenshotClip;
  /** Hides default white background and allows capturing screenshots with transparency. Not applicable to `'jpeg'` images. Defaults to `false`. */
  omitBackground?: boolean;
  /** Specify locators that should be masked when the screenshot is taken. */
  mask?: Locator[];
  /** Specify the color of the overlay box for masked elements, in CSS color format. Defaults to `'#FF00FF'`. */
  maskColor?: string;
  /** When set to `'disabled'`, stops CSS animations, CSS transitions and Web Animations. Defaults to `'allow'`. */
  animations?: 'disabled' | 'allow';
  /** When set to `'hide'`, screenshot will hide text caret. Defaults to `'hide'`. */
  caret?: 'hide' | 'initial';
  /** When set to `'css'`, screenshot has a single pixel per CSS pixel. Defaults to `'device'`. */
  scale?: 'css' | 'device';
  /** Stylesheet text to apply while making the screenshot (<= 1 MiB). */
  style?: string;
  /** Maximum time in milliseconds. */
  timeout?: number;
}

export interface PdfMargin {
  top?: string | number;
  right?: string | number;
  bottom?: string | number;
  left?: string | number;
}

export interface PdfOptions {
  /** Scale of the webpage rendering. Defaults to `1`. Must be between `0.1` and `2`. */
  scale?: number;
  /** Display header and footer. Defaults to `false`. */
  displayHeaderFooter?: boolean;
  /** HTML template for the print header. */
  headerTemplate?: string;
  /** HTML template for the print footer. */
  footerTemplate?: string;
  /** Print background graphics. Defaults to `false`. */
  printBackground?: boolean;
  /** Paper orientation. Defaults to `false`. */
  landscape?: boolean;
  /** Paper ranges to print, e.g., `'1-5, 8, 11-13'`. Defaults to all pages. */
  pageRanges?: string;
  /** Paper format (e.g. `'Letter'`, `'A4'`). Takes priority over `width` and `height`. */
  format?: string;
  /** Paper width, accepts values labeled with units (`px`, `in`, `cm`, `mm`). */
  width?: string | number;
  /** Paper height, accepts values labeled with units (`px`, `in`, `cm`, `mm`). */
  height?: string | number;
  /** Paper margins, defaults to none (`0`). */
  margin?: PdfMargin;
  /** Give any CSS `@page` size priority over `width`/`height`/`format`. Defaults to `false`. */
  preferCSSPageSize?: boolean;
  /** File path to save the PDF to. */
  path?: string;
  /** Embed the document outline into the PDF. Defaults to `false`. */
  outline?: boolean;
  /** Generate tagged (accessible) PDF. Defaults to `false`. */
  tagged?: boolean;
}

export interface VisualDiffOptions {
  threshold?: number;
  maxDiffPixels?: number;
  maxDiffPixelRatio?: number;
  animations?: 'disabled' | 'allow';
  mask?: Locator[];
  fullPage?: boolean;
  /** An object which specifies clipping of the resulting image. */
  clip?: ScreenshotClip;
  /** Path(s) to stylesheet file(s) applied while making the screenshot (resolved relative to cwd, <= 1 MiB total). */
  stylePath?: string | string[];
  /** Hides default white background and captures an alpha-preserving PNG. */
  omitBackground?: boolean;
  /** Color of the overlay box for masked elements in CSS color format. Defaults to `'#FF00FF'`. */
  maskColor?: string;
  /** When set to `'hide'`, screenshot hides text caret. Defaults to `'hide'`. */
  caret?: 'hide' | 'initial';
  /** When set to `'css'`, screenshot has a single pixel per CSS pixel. Defaults to `'device'`. */
  scale?: 'css' | 'device';
  /** Time to retry the assertion for in milliseconds. */
  timeout?: number;
}

export interface LocatorFilterOptions {
  hasText?: string | RegExp;
  hasNotText?: string | RegExp;
  has?: Locator;
  hasNot?: Locator;
  visible?: boolean;
}

export interface SelectOptionInput {
  label?: string;
  value?: string;
  index?: number;
}

/** An in-memory file for `setInputFiles`; `mimeType` may be empty (guessed from `name`). */
export interface FilePayload {
  name: string;
  mimeType: string;
  buffer: BinaryBuffer;
}

export interface Locator {
  locator(selector: string, options?: LocatorFilterOptions): Locator;
  getByRole(role: AriaRole, options?: ByRoleOptions): Locator;
  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTestId(testId: string | RegExp): Locator;
  filter(options: LocatorFilterOptions): Locator;
  and(other: Locator): Locator;
  or(other: Locator): Locator;
  first(): Locator;
  last(): Locator;
  nth(index: number): Locator;
  /** Returns the `Page` this locator belongs to. */
  page(): Page;

  click(options?: ClickOptions): Promise<void>;
  dblclick(options?: ClickOptions): Promise<void>;
  fill(value: string, options?: FillOptions): Promise<void>;
  clear(options?: TimeoutOption): Promise<void>;
  press(key: string, options?: PressOptions): Promise<void>;
  pressSequentially(text: string, options?: { delay?: number; timeout?: number }): Promise<void>;
  /** @deprecated Use `pressSequentially` or `fill` instead. */
  type(
    text: string,
    options?: { delay?: number; noWaitAfter?: boolean; timeout?: number }
  ): Promise<void>;
  /** Dispatches a DOM event on the matching element. */
  dispatchEvent(
    type: string,
    eventInit?: unknown,
    options?: TimeoutOption
  ): Promise<void>;
  selectOption(
    values: string | string[] | SelectOptionInput | SelectOptionInput[],
    options?: SelectOptionOptions
  ): Promise<string[]>;
  check(options?: CheckOptions): Promise<void>;
  uncheck(options?: CheckOptions): Promise<void>;
  /** `check()` when `checked`, else `uncheck()`. */
  setChecked(checked: boolean, options?: CheckOptions): Promise<void>;
  hover(options?: HoverOptions): Promise<void>;
  focus(options?: TimeoutOption): Promise<void>;
  /** Calls `blur` on the matching element. */
  blur(options?: TimeoutOption): Promise<void>;
  /** Dispatches a touch tap on the matching element (requires `hasTouch: true` on the context). */
  tap(options?: TapOptions): Promise<void>;
  /** Selects all text content of the matching element. */
  selectText(options?: ForceTimeoutOptions): Promise<void>;
  /** Highlights the matching element(s) with a visual overlay for debugging. */
  highlight(): Promise<void>;
  scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void>;
  /**
   * File paths, or in-memory files (not both in one call); `[]` clears the selection. Fires
   * `input` and `change`.
   */
  setInputFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    options?: SetInputFilesOptions
  ): Promise<void>;

  textContent(options?: TimeoutOption): Promise<string | null>;
  /** Returns `node.textContent` for all matching elements (no waiting). */
  allTextContents(): Promise<string[]>;
  /** The element's accessibility tree as YAML, the form `toMatchAriaSnapshot` templates use. */
  ariaSnapshot(options?: TimeoutOption): Promise<string>;
  innerText(options?: TimeoutOption): Promise<string>;
  /** Returns `element.innerText` for all matching elements (no waiting). */
  allInnerTexts(): Promise<string[]>;
  /** Returns `element.innerHTML` for the single matching element. */
  innerHTML(options?: TimeoutOption): Promise<string>;
  inputValue(options?: TimeoutOption): Promise<string>;
  getAttribute(name: string, options?: TimeoutOption): Promise<string | null>;
  isVisible(options?: TimeoutOption): Promise<boolean>;
  isHidden(options?: TimeoutOption): Promise<boolean>;
  isEnabled(options?: TimeoutOption): Promise<boolean>;
  isDisabled(options?: TimeoutOption): Promise<boolean>;
  isEditable(options?: TimeoutOption): Promise<boolean>;
  isChecked(options?: TimeoutOption): Promise<boolean>;
  waitFor(options?: LocatorWaitForOptions): Promise<void>;
  count(): Promise<number>;
  all(): Promise<Locator[]>;
  boundingBox(
    options?: TimeoutOption
  ): Promise<{ x: number; y: number; width: number; height: number } | null>;
  screenshot(options?: ScreenshotOptions): Promise<Uint8Array>;
  dragTo(target: Locator, options?: DragToOptions): Promise<void>;
  /** Returns Playwright-style locator description (e.g. `locator('li').first()`). */
  toString(): string;
  /** Returns a cloned locator with a custom description surfaced in errors and traces. */
  describe(description: string): Locator;
  /** Locates an iframe matching `selector` within this locator's subtree. */
  frameLocator(selector: string): FrameLocator;
  contentFrame(): FrameLocator;
  /** Runs `fn(element, arg)` in the page on the single matching element. */
  evaluate<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: TimeoutOption
  ): Promise<R>;
  /** Runs `fn(elements, arg)` in the page on every matching element (no waiting). */
  evaluateAll<R, Arg = unknown>(
    fn: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  /** Runs `fn(element, arg)` in the page on the single matching element and returns a `JSHandle`. */
  evaluateHandle<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: TimeoutOption
  ): Promise<JSHandle<Awaited<R>>>;
  /** Resolves to the `ElementHandle` for the single matching element (waits until attached). */
  elementHandle(options?: TimeoutOption): Promise<ElementHandle | null>;
  /** Resolves to `ElementHandle`s for all matching elements (no waiting). */
  elementHandles(): Promise<ElementHandle[]>;
}

export interface FrameLocator {
  locator(selector: string, options?: LocatorFilterOptions): Locator;
  frameLocator(selector: string): FrameLocator;
  getByRole(role: AriaRole, options?: ByRoleOptions): Locator;
  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTestId(testId: string | RegExp): Locator;
  owner(): Locator;
  first(): FrameLocator;
  last(): FrameLocator;
  nth(index: number): FrameLocator;
}

/** A frame of the page (Playwright's `Frame`, covering main, same-origin, and cross-origin frames). */
export interface Frame {
  page(): Page;
  url(): string;
  /** The `name` attribute of its `<iframe>` (or its `id`); empty for the main frame. */
  name(): string;
  title(): Promise<string>;
  parentFrame(): Frame | null;
  childFrames(): Frame[];
  isDetached(): boolean;
  evaluate<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>>;
  $(selector: string, options?: { strict?: boolean }): Promise<ElementHandle | null>;
  $$(selector: string): Promise<ElementHandle[]>;
  $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  waitForSelector(selector: string, options?: WaitForSelectorOptions): Promise<ElementHandle | null>;
  goto(
    url: string,
    options?: {
      timeout?: number;
      waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
      referer?: string;
    }
  ): Promise<Response | null>;
  waitForLoadState(
    state?: 'load' | 'domcontentloaded' | 'networkidle',
    options?: TimeoutOption
  ): Promise<void>;
  content(): Promise<string>;
  locator(selector: string, options?: LocatorFilterOptions): Locator;
  frameLocator(selector: string): FrameLocator;
  getByRole(role: AriaRole, options?: ByRoleOptions): Locator;
  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTestId(testId: string | RegExp): Locator;
  click(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  dblclick(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  fill(selector: string, value: string, options?: FillOptions & { strict?: boolean }): Promise<void>;
  focus(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<void>;
  hover(selector: string, options?: HoverOptions & { strict?: boolean }): Promise<void>;
  press(selector: string, key: string, options?: PressOptions & { strict?: boolean }): Promise<void>;
  check(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  uncheck(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  setChecked(selector: string, checked: boolean, options?: CheckOptions & { strict?: boolean }): Promise<void>;
  tap(selector: string, options?: TapOptions & { strict?: boolean }): Promise<void>;
  /** @deprecated Use `locator.pressSequentially` or `fill` instead. */
  type(
    selector: string,
    text: string,
    options?: { delay?: number; noWaitAfter?: boolean; timeout?: number; strict?: boolean }
  ): Promise<void>;
  dispatchEvent(
    selector: string,
    type: string,
    eventInit?: unknown,
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<void>;
  selectOption(
    selector: string,
    values: string | string[] | SelectOptionInput | SelectOptionInput[] | null,
    options?: SelectOptionOptions & { strict?: boolean }
  ): Promise<string[]>;
  setInputFiles(selector: string, files: string | string[] | FilePayload | FilePayload[], options?: SetInputFilesOptions & { strict?: boolean }): Promise<void>;
  textContent(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  innerText(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  innerHTML(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  getAttribute(selector: string, name: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  inputValue(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  isVisible(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isHidden(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEnabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isDisabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isChecked(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEditable(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
}

export type DialogType = 'alert' | 'confirm' | 'prompt' | 'beforeunload';

/** A message the page wrote to its console, delivered to `page.on('console', …)`. */
export interface ConsoleMessage {
  /** `'log'`, `'info'`, `'debug'`, `'warning'`, `'error'`, or another console method (`'dir'`, `'table'`, `'trace'`, `'assert'`…). */
  type(): string;
  text(): string;
  /** List of arguments passed to a `console` function call as JSHandles. */
  args(): JSHandle[];
  /** Source location of the console call (`url`, 0-based `lineNumber` and `columnNumber`). */
  location(): { url: string; lineNumber: number; columnNumber: number };
  page(): Page;
}

export interface Dialog {
  type(): DialogType;
  message(): string;
  defaultValue(): string;
  accept(promptText?: string): Promise<void>;
  dismiss(): Promise<void>;
}

/** A file chooser dialog opened by the page (`page.on('filechooser')` / `waitForEvent('filechooser')`). */
export interface FileChooser {
  /** Returns the page this file chooser belongs to. */
  page(): Page;
  /** Returns a locator for the `<input type="file">` element associated with this file chooser. */
  element(): Locator;
  /** Returns whether this file chooser accepts multiple files. */
  isMultiple(): boolean;
  /**
   * Sets the value of the file input this chooser is associated with.
   * Accepts file path(s) or in-memory `{ name, mimeType, buffer }` payloads (not mixed);
   * pass `[]` to clear the selection.
   */
  setFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    options?: TimeoutOption
  ): Promise<void>;
}

/** A dedicated WebWorker (`page.workers()`) or service worker (`context.serviceWorkers()`). */
export interface Worker {
  url(): string;
  evaluate<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>>;
  on(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  once(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  off(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  waitForEvent(event: 'close', optionsOrPredicate?: WaitForEventOptions<Worker>): Promise<Worker>;
  waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<unknown>): Promise<unknown>;
}

/** A file the page downloaded; stored privately for the context and removed with it. */
export interface Download {
  url(): string;
  suggestedFilename(): string;
  page(): Page;
  /** Waits for the download to finish; rejects if it failed or was canceled. */
  path(): Promise<string>;
  saveAs(path: string): Promise<void>;
  /** `null` when the download completed, else why it did not. */
  failure(): Promise<string | null>;
  createReadStream(): Promise<DownloadReadStream | null>;
  delete(): Promise<void>;
  cancel(): Promise<void>;
}

export interface Cookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  expires: number;
  httpOnly: boolean;
  secure: boolean;
  sameSite: 'Strict' | 'Lax' | 'None';
}

export interface AddCookieInput {
  name: string;
  value: string;
  url?: string;
  domain?: string;
  path?: string;
  expires?: number;
  httpOnly?: boolean;
  secure?: boolean;
  sameSite?: 'Strict' | 'Lax' | 'None';
}

export interface StorageStateOptions {
  path?: string;
  indexedDB?: boolean;
}

export interface BindingSource {
  context: BrowserContext;
  page: Page;
  frame: Frame;
}

export interface ExposeBindingOptions {
  handle?: boolean;
}

export interface StorageStateIndexedDBIndex {
  name: string;
  keyPath?: string;
  keyPathArray?: string[];
  multiEntry: boolean;
  unique: boolean;
}

export interface StorageStateIndexedDBRecord {
  key?: unknown;
  keyEncoded?: unknown;
  value?: unknown;
  valueEncoded?: unknown;
}

export interface StorageStateIndexedDBStore {
  name: string;
  autoIncrement: boolean;
  keyPath?: string;
  keyPathArray?: string[];
  records: StorageStateIndexedDBRecord[];
  indexes: StorageStateIndexedDBIndex[];
}

export interface StorageStateIndexedDB {
  name: string;
  version: number;
  stores: StorageStateIndexedDBStore[];
}

export interface StorageStateOrigin {
  origin: string;
  localStorage: Array<{ name: string; value: string }>;
  indexedDB?: StorageStateIndexedDB[];
}

export interface StorageState {
  cookies: Cookie[];
  origins: StorageStateOrigin[];
}

export interface RouteFulfillOptions {
  /** A response from `route.fetch()`: supplies the status, headers and body left out. */
  response?: APIResponse;
  status?: number;
  headers?: Record<string, string>;
  contentType?: string;
  body?: string | Uint8Array;
  json?: unknown;
}

export interface RouteOverrides {
  url?: string;
  method?: string;
  headers?: Record<string, string>;
  postData?: string | Uint8Array;
}

export interface RouteFromHAROptions {
  /** Only requests matching this glob or RegExp are routed from or recorded to the HAR. */
  url?: string | RegExp;
  /** What to do when a request is not found in the HAR (`'abort'` by default). */
  notFound?: 'abort' | 'fallback';
  /** If true, records live network traffic into the HAR file instead of replaying it. */
  update?: boolean;
  /** Amount of detail recorded when `update: true` (`'minimal'` by default). */
  updateMode?: 'full' | 'minimal';
  /** How response bodies are stored when `update: true` (`'attach'` for `.zip`, `'embed'` for `.har`). */
  updateContent?: 'embed' | 'attach';
}

export interface RecordHarOptions {
  /** Filesystem path to write the HAR archive (`.har` or `.zip`). */
  path: string;
  /** Amount of detail recorded (`'full'` by default). */
  mode?: 'full' | 'minimal';
  /** How response bodies are stored (`'embed'`, `'attach'`, or `'omit'`). */
  content?: 'embed' | 'attach' | 'omit';
  /** Deprecated alias for `content: 'omit'`. */
  omitContent?: boolean;
  /** Optional glob or RegExp to filter which requests are recorded. */
  urlFilter?: string | RegExp;
}

export interface Route {
  request(): Request;
  fulfill(options?: RouteFulfillOptions): Promise<void>;
  abort(errorCode?: string): Promise<void>;
  continue(options?: RouteOverrides): Promise<void>;
  /** Hands the request to the next matching handler (or the network), with overrides. */
  fallback(options?: RouteOverrides): Promise<void>;
  /** Performs the request from the test side (cookies of the context) and returns its response. */
  fetch(options?: RouteOverrides & { maxRedirects?: number; timeout?: number }): Promise<APIResponse>;
}

/** A handle to an intercepted WebSocket connection (`page.routeWebSocket` / `context.routeWebSocket`). */
export interface WebSocketRoute {
  /** URL of the WebSocket created in the page. */
  url(): string;
  /** Sends a message to the WebSocket (to the page, or to the server on the handle returned by `connectToServer()`). */
  send(message: string | BinaryBuffer): void;
  /** Closes one side of the WebSocket connection. */
  close(options?: { code?: number; reason?: string }): Promise<void>;
  /** Registers a handler for messages sent by the page (or by the server on the handle returned by `connectToServer()`). */
  onMessage(handler: (message: string | BinaryBuffer) => void | Promise<void>): void;
  /** Registers a handler for when the page (or server) closes the WebSocket. */
  onClose(handler: (code?: number, reason?: string) => void | Promise<void>): void;
  /** Connects to the actual WebSocket server and returns a server-side `WebSocketRoute` handle. */
  connectToServer(): WebSocketRoute;
}

export interface RequestTiming {
  startTime: number;
  domainLookupStart: number;
  domainLookupEnd: number;
  connectStart: number;
  secureConnectionStart: number;
  connectEnd: number;
  requestStart: number;
  responseStart: number;
  responseEnd: number;
}

export interface RequestSizes {
  requestBodySize: number;
  requestHeadersSize: number;
  responseBodySize: number;
  responseHeadersSize: number;
}

export interface ResponseSecurityDetails {
  issuer?: string;
  protocol?: string;
  subjectName?: string;
  validFrom?: number;
  validTo?: number;
}

export interface ResponseServerAddr {
  ipAddress: string;
  port: number;
}

export interface Request {
  url(): string;
  method(): string;
  /** Headers the engine reports (may be empty on WebKit; see the docs). */
  headers(): Record<string, string>;
  allHeaders(): Promise<Record<string, string>>;
  headersArray(): Promise<Array<{ name: string; value: string }>>;
  headerValue(name: string): Promise<string | null>;
  headerValues(name: string): Promise<string[]>;
  postData(): string | null;
  postDataBuffer(): BinaryBuffer | null;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  postDataJSON(): any;
  resourceType(): string;
  isNavigationRequest(): boolean;
  frame(): Frame;
  redirectedFrom(): Request | null;
  redirectedTo(): Request | null;
  sizes(): Promise<RequestSizes>;
  timing(): RequestTiming;
  serviceWorker(): Worker | null;
  existingResponse(): Response | null;
  response(): Promise<Response | null>;
  failure(): { errorText: string } | null;
}

export interface Response {
  url(): string;
  status(): number;
  statusText(): string;
  ok(): boolean;
  headers(): Record<string, string>;
  allHeaders(): Promise<Record<string, string>>;
  headersArray(): Promise<Array<{ name: string; value: string }>>;
  headerValue(name: string): Promise<string | null>;
  headerValues(name: string): Promise<string[]>;
  request(): Request;
  frame(): Frame;
  finished(): Promise<null | Error>;
  securityDetails(): Promise<ResponseSecurityDetails | null>;
  serverAddr(): Promise<ResponseServerAddr | null>;
  fromServiceWorker(): boolean;
  httpVersion(): Promise<string>;
  /** Raw response body. Rejects if the browser no longer holds it (e.g. after a navigation). */
  body(): Promise<Uint8Array>;
  text(): Promise<string>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  json(): Promise<any>;
}

export interface EmulateMediaOptions {
  media?: 'screen' | 'print' | null;
  colorScheme?: 'light' | 'dark' | 'no-preference' | null;
  reducedMotion?: 'reduce' | 'no-preference' | null;
  forcedColors?: 'active' | 'none' | null;
  contrast?: 'more' | 'no-preference' | null;
}

export type LoadState = 'load' | 'domcontentloaded' | 'networkidle';

export interface Keyboard {
  press(key: string): Promise<void>;
  type(text: string, options?: { delay?: number }): Promise<void>;
  down(key: string): Promise<void>;
  up(key: string): Promise<void>;
  insertText(text: string): Promise<void>;
}

export interface Touchscreen {
  /** Dispatches a `touchstart` and `touchend` event at `(x, y)` (requires `hasTouch: true`). */
  tap(x: number, y: number): Promise<void>;
}

export interface Mouse {
  /** `steps` evenly spaced moves from the last position; while a button is down they are drag events. */
  move(x: number, y: number, options?: { steps?: number }): Promise<void>;
  /** Press at the pointer's last position and keep the button held until `up()`. */
  down(options?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }): Promise<void>;
  up(options?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }): Promise<void>;
  /**
   * A wheel event at the pointer's last position, deltas in CSS pixels. It scrolls what is under
   * the pointer unless the page cancels it; the scroll may land after this resolves, so poll for it.
   */
  wheel(deltaX: number, deltaY: number): Promise<void>;
  click(x: number, y: number, options?: { button?: 'left' | 'right' | 'middle'; clickCount?: number; delay?: number }): Promise<void>;
  dblclick(x: number, y: number, options?: { button?: 'left' | 'right' | 'middle'; delay?: number }): Promise<void>;
}

export interface ViewportSize {
  width: number;
  height: number;
}

export interface AddScriptTagOptions {
  /** URL of a script to be added. */
  url?: string;
  /** Path to the JavaScript file to be injected into the page. */
  path?: string;
  /** Raw JavaScript content to be injected into the page. */
  content?: string;
  /** Script type (e.g. `'module'` to load an ES module). */
  type?: string;
  /** Optional `id` attribute to set on the injected `<script>` element. */
  id?: string;
}

export interface AddStyleTagOptions {
  /** URL of the `<link rel="stylesheet">` tag to be added. */
  url?: string;
  /** Path to the CSS file to be injected into the page. */
  path?: string;
  /** Raw CSS content to be injected into the page. */
  content?: string;
}

export interface AddLocatorHandlerOptions {
  /**
   * By default, after the handler finishes PlayRight waits until the locator becomes hidden.
   * Set to `true` to opt out of waiting.
   */
  noWaitAfter?: boolean;
  /** Maximum number of times this handler should be run. Defaults to unlimited. */
  times?: number;
}

export type WaitForEventOptions<T = unknown> =
  | (TimeoutOption & { predicate?: (arg: T) => boolean | Promise<boolean> })
  | ((arg: T) => boolean | Promise<boolean>);

export interface Page {
  goto(
    url: string,
    options?: {
      /**
       * `'load'` (default) waits for the load event; `'domcontentloaded'` / `'commit'` return
       * once the document is interactive. `'smart'` (also used for `'networkidle'`) waits for
       * the network and the DOM to go quiet. With `use.settleMode` set to `'smart'`, `'load'` or
       * `'none'`, the default is `'smart'`.
       */
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
      timeout?: number;
      /** Referer header value. */
      referer?: string;
    }
  ): Promise<Response | null>;
  /** `waitUntil` as in `goto`. */
  reload(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null>;
  /** Shorthand for `page.locator(selector).fill(value)` (non-strict by default). */
  fill(selector: string, value: string, options?: FillOptions & { strict?: boolean }): Promise<void>;
  click(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  dblclick(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  focus(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<void>;
  hover(selector: string, options?: HoverOptions & { strict?: boolean }): Promise<void>;
  press(selector: string, key: string, options?: PressOptions & { strict?: boolean }): Promise<void>;
  check(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  uncheck(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  setChecked(selector: string, checked: boolean, options?: CheckOptions & { strict?: boolean }): Promise<void>;
  tap(selector: string, options?: TapOptions & { strict?: boolean }): Promise<void>;
  /** @deprecated Use `locator.pressSequentially` or `fill` instead. */
  type(
    selector: string,
    text: string,
    options?: { delay?: number; noWaitAfter?: boolean; timeout?: number; strict?: boolean }
  ): Promise<void>;
  dispatchEvent(
    selector: string,
    type: string,
    eventInit?: unknown,
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<void>;
  selectOption(
    selector: string,
    values: string | string[] | SelectOptionInput | SelectOptionInput[] | null,
    options?: SelectOptionOptions & { strict?: boolean }
  ): Promise<string[]>;
  setInputFiles(selector: string, files: string | string[] | FilePayload | FilePayload[], options?: SetInputFilesOptions & { strict?: boolean }): Promise<void>;
  textContent(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  innerText(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  innerHTML(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  getAttribute(selector: string, name: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  inputValue(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  isVisible(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isHidden(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEnabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isDisabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isChecked(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEditable(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  /** Replaces the extra HTTP headers sent with every request on this page. */
  setExtraHTTPHeaders(headers: Record<string, string>): Promise<void>;
  waitForNavigation(options?: {
    url?: string | RegExp | ((url: URL) => boolean);
    waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
    timeout?: number;
  }): Promise<Response | null>;
  /** Waits as `goto` does. */
  goBack(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null>;
  /** Waits as `goto` does. */
  goForward(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null>;
  url(): string;
  title(): Promise<string>;
  content(): Promise<string>;
  /** Replaces the page's HTML markup and waits for the requested load state (`waitUntil` as in `goto`). */
  setContent(
    html: string,
    options?: {
      timeout?: number;
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    }
  ): Promise<void>;
  setViewportSize(size: { width: number; height: number }): Promise<void>;
  /** The page's viewport size, or `null` when it has none. */
  viewportSize(): ViewportSize | null;
  evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
  evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>>;
  $(selector: string, options?: { strict?: boolean }): Promise<ElementHandle | null>;
  $$(selector: string): Promise<ElementHandle[]>;
  $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
  waitForSelector(selector: string, options?: WaitForSelectorOptions): Promise<ElementHandle | null>;
  waitForFunction<R, Arg>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg: Arg,
    options?: WaitForFunctionOptions
  ): Promise<JSHandle<Awaited<R>>>;
  waitForFunction<R = unknown>(
    pageFunction: (() => R | Promise<R>) | string,
    arg?: unknown,
    options?: WaitForFunctionOptions
  ): Promise<JSHandle<Awaited<R>>>;
  addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void>;
  /** Adds a function called `name` on the `window` object of every frame in this page. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  exposeFunction(name: string, callback: (...args: any[]) => any): Promise<void>;
  /**
   * Adds a function called `name` on the `window` object of every frame in this page, passing
   * `{ context, page, frame }` as the first argument to `callback`.
   */
  exposeBinding(
    name: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    callback: (source: BindingSource, ...args: any[]) => any,
    options?: ExposeBindingOptions
  ): Promise<void>;
  /** Injects a `<script>` tag into the page from a URL, local file path, or raw content. */
  addScriptTag(options: AddScriptTagOptions): Promise<void>;
  /** Injects a `<link rel="stylesheet">` or `<style>` tag into the page from a URL, local file path, or raw content. */
  addStyleTag(options: AddStyleTagOptions): Promise<void>;
  /** Changes the default timeout (ms) for actions and waits on this page (`0` disables). */
  setDefaultTimeout(timeout: number): void;
  /** Changes the default navigation timeout (ms) for this page (`0` disables). */
  setDefaultNavigationTimeout(timeout: number): void;
  waitForURL(
    url: string | RegExp | ((url: URL) => boolean),
    options?: {
      timeout?: number;
      waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
    }
  ): Promise<void>;
  waitForTimeout(timeout: number): Promise<void>;
  /**
   * Pauses script execution when running with `PWDEBUG=1`, `playright test --debug`,
   * `PLAYRIGHT_PAUSE_FILE`, or interactively in headed mode. In non-interactive headless
   * mode without `PWDEBUG`, logs a notice and returns immediately.
   */
  pause(): Promise<void>;
  waitForLoadState(state?: LoadState, options?: TimeoutOption): Promise<void>;
  emulateMedia(options?: EmulateMediaOptions): Promise<void>;
  waitForResponse(
    predicate: string | RegExp | ((res: Response) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Response>;
  waitForRequest(
    predicate: string | RegExp | ((req: Request) => boolean | Promise<boolean>),
    options?: TimeoutOption
  ): Promise<Request>;
  route(
    url: string | RegExp | ((url: URL) => boolean),
    handler: (route: Route, request: Request) => Promise<void> | void,
    options?: { times?: number }
  ): Promise<void>;
  /** Serves matching requests from a HAR file, or records live traffic when `options.update` is true. */
  routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void>;
  /** Intercepts WebSocket connections matching `url` in this page. */
  routeWebSocket(
    url: string | RegExp | ((url: URL) => boolean),
    handler: (ws: WebSocketRoute) => Promise<void> | void
  ): Promise<void>;
  unroute(url: string | RegExp | ((url: URL) => boolean), handler?: (route: Route, request: Request) => Promise<void> | void): Promise<void>;
  unrouteAll(): Promise<void>;
  screenshot(options?: ScreenshotOptions): Promise<Uint8Array>;
  /**
   * Generates a PDF of the page with `print` CSS media (Chromium only; WebKit rejects with
   * `UnsupportedByEngine`).
   */
  pdf(options?: PdfOptions): Promise<BinaryBuffer>;
  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  on(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  on(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  on(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  on(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  on(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  on(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  on(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  on(event: string, listener: (...args: unknown[]) => void): void;
  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  once(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  once(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  once(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  once(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  once(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  once(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  once(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  once(event: string, listener: (...args: unknown[]) => void): void;
  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  off(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  off(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  off(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  off(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  off(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  off(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  off(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  off(event: string, listener: (...args: unknown[]) => void): void;
  addListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  addListener(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  addListener(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  addListener(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  addListener(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  addListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  addListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  addListener(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  addListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  addListener(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  addListener(event: string, listener: (...args: unknown[]) => void): void;
  removeListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  removeListener(event: 'filechooser', listener: (fileChooser: FileChooser) => void | Promise<void>): void;
  removeListener(event: 'worker', listener: (worker: Worker) => void | Promise<void>): void;
  removeListener(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  removeListener(event: 'download', listener: (download: Download) => void | Promise<void>): void;
  removeListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  removeListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  removeListener(event: 'request', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'response', listener: (response: Response) => void | Promise<void>): void;
  removeListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): void;
  removeListener(event: 'frameattached', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: 'framenavigated', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: 'framedetached', listener: (frame: Frame) => void | Promise<void>): void;
  removeListener(event: string, listener: (...args: unknown[]) => void): void;
  removeAllListeners(event?: string): void;
  waitForEvent(event: 'popup', options?: TimeoutOption): Promise<Page>;
  waitForEvent(event: 'download', options?: TimeoutOption): Promise<Download>;
  waitForEvent(event: 'dialog', options?: TimeoutOption): Promise<Dialog>;
  waitForEvent(
    event: 'filechooser',
    optionsOrPredicate?: WaitForEventOptions<FileChooser>
  ): Promise<FileChooser>;
  waitForEvent(
    event: 'worker',
    optionsOrPredicate?: WaitForEventOptions<Worker>
  ): Promise<Worker>;
  waitForEvent(event: 'request', options?: TimeoutOption): Promise<Request>;
  waitForEvent(event: 'response', options?: TimeoutOption): Promise<Response>;
  waitForEvent(event: 'requestfinished', options?: TimeoutOption): Promise<Request>;
  waitForEvent(event: 'requestfailed', options?: TimeoutOption): Promise<Request>;
  waitForEvent(
    event: 'frameattached',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(
    event: 'framenavigated',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(
    event: 'framedetached',
    optionsOrPredicate?: WaitForEventOptions<Frame>
  ): Promise<Frame>;
  waitForEvent(event: string, options?: TimeoutOption): Promise<unknown>;
  listenerCount(event: string): number;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  prependListener(event: string, listener: (...args: any[]) => unknown): this;
  /** Returns recent console messages logged on this page. */
  consoleMessages(): Promise<ConsoleMessage[]>;
  /** Returns recent uncaught page errors thrown on this page. */
  pageErrors(): Promise<Error[]>;
  /** Returns recent network requests issued by this page. */
  requests(): Promise<Request[]>;
  /** Triggers garbage collection in the page's JavaScript engine (Chromium only; no-op on WebKit). */
  requestGC(): Promise<void>;
  /** Coverage API (unsupported on PlayRight; methods reject with a clear error). */
  readonly coverage: {
    startJSCoverage(options?: Record<string, unknown>): Promise<void>;
    stopJSCoverage(): Promise<unknown[]>;
    startCSSCoverage(options?: Record<string, unknown>): Promise<void>;
    stopCSSCoverage(): Promise<unknown[]>;
  };
  /** Brings page to front (activates tab). Chromium only. */
  bringToFront(): Promise<void>;
  /** Returns the opener for popup pages and `null` for others (or if the opener has been closed). */
  opener(): Promise<Page | null>;
  /** Returns all dedicated WebWorkers associated with this page. */
  workers(): Worker[];
  /**
   * Registers a handler that runs when `locator` becomes visible and may block an action.
   * Actions with `force: true` and actions inside a handler do not trigger locator handlers.
   */
  addLocatorHandler(
    locator: Locator,
    handler: (locator: Locator) => Promise<void> | void,
    options?: AddLocatorHandlerOptions
  ): Promise<void>;
  /** Removes all locator handlers previously registered for `locator`. */
  removeLocatorHandler(locator: Locator): Promise<void>;
  close(): Promise<void>;
  isClosed(): boolean;
  /** Video object associated with this page, or `null` if video recording is disabled. */
  video(): Video | null;
  context(): BrowserContext;
  /** The context's API request context (shares its cookies). */
  readonly request: APIRequestContext;
  /** The context's fake clock. */
  readonly clock: Clock;
  mainFrame(): Frame;
  /** Live frames of the page (main frame, same-origin and cross-origin iframes). */
  frames(): Frame[];
  frame(selector: string | { name?: string; url?: string | RegExp | ((url: URL) => boolean) }): Frame | null;

  frameLocator(selector: string): FrameLocator;
  dragAndDrop(
    source: string,
    target: string,
    options?: DragToOptions & { strict?: boolean }
  ): Promise<void>;

  locator(selector: string, options?: LocatorFilterOptions): Locator;
  getByRole(role: AriaRole, options?: ByRoleOptions): Locator;
  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTestId(testId: string | RegExp): Locator;

  keyboard: Keyboard;
  mouse: Mouse;
  touchscreen: Touchscreen;
}

/** Fake time for the pages of a context (Playwright's `Clock`). */
export interface Clock {
  install(options?: { time?: number | string | Date }): Promise<void>;
  fastForward(ticks: number | string): Promise<void>;
  pauseAt(time: number | string | Date): Promise<void>;
  resume(): Promise<void>;
  runFor(ticks: number | string): Promise<void>;
  setFixedTime(time: number | string | Date): Promise<void>;
  setSystemTime(time: number | string | Date): Promise<void>;
}

export interface BrowserContext {
  /** API request context sharing this context's cookies, `baseURL` and extra headers. */
  readonly request: APIRequestContext;
  /** Fake time for this context's pages. */
  readonly clock: Clock;
  /** Tracing controller for recording Playwright-compatible `trace.zip` archives. */
  readonly tracing: Tracing;
  /** Routes the requests of every page of the context, pages opened later included. */
  route(
    url: string | RegExp | ((url: URL) => boolean),
    handler: (route: Route, request: Request) => Promise<void> | void,
    options?: { times?: number }
  ): Promise<void>;
  /** Serves matching requests from a HAR file for every page of the context, or records when `options.update` is true. */
  routeFromHAR(har: string, options?: RouteFromHAROptions): Promise<void>;
  /** Intercepts WebSocket connections matching `url` across every page in this context, pages opened later included. */
  routeWebSocket(
    url: string | RegExp | ((url: URL) => boolean),
    handler: (ws: WebSocketRoute) => Promise<void> | void
  ): Promise<void>;
  unroute(url: string | RegExp | ((url: URL) => boolean), handler?: (route: Route, request: Request) => Promise<void> | void): Promise<void>;
  unrouteAll(): Promise<void>;
  newPage(): Promise<Page>;
  pages(): Page[];
  /** Returns all existing service workers in this context (Chromium only; empty on WebKit). */
  serviceWorkers(): Worker[];
  on(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  on(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  on(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  on(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  on(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  on(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  on(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  once(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  once(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  once(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  once(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  once(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  once(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  once(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  off(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  off(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  off(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  off(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  off(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  off(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  off(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  addListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  addListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  addListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  addListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  addListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  addListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  addListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  addListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  addListener(event: string, listener: (...args: unknown[]) => void): this;
  removeListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  removeListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  removeListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  removeListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  removeListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  removeListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  removeListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  removeListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  removeListener(event: string, listener: (...args: unknown[]) => void): this;
  prependListener(event: 'page', listener: (page: Page) => void | Promise<void>): this;
  prependListener(event: 'serviceworker', listener: (worker: Worker) => void | Promise<void>): this;
  prependListener(event: 'close', listener: (context: BrowserContext) => void | Promise<void>): this;
  prependListener(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): this;
  prependListener(event: 'pageerror', listener: (error: Error) => void | Promise<void>): this;
  prependListener(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): this;
  prependListener(event: 'request', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: 'response', listener: (response: Response) => void | Promise<void>): this;
  prependListener(event: 'requestfinished', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: 'requestfailed', listener: (request: Request) => void | Promise<void>): this;
  prependListener(event: string, listener: (...args: unknown[]) => void): this;
  removeAllListeners(event?: string): this;
  listenerCount(event: string): number;
  backgroundPages(): Page[];
  setStorageState(storageState: string | StorageState): Promise<void>;
  browser(): Browser | null;
  waitForEvent(event: 'page', optionsOrPredicate?: WaitForEventOptions<Page>): Promise<Page>;
  waitForEvent(
    event: 'serviceworker',
    optionsOrPredicate?: WaitForEventOptions<Worker>
  ): Promise<Worker>;
  waitForEvent(event: 'close', optionsOrPredicate?: WaitForEventOptions<BrowserContext>): Promise<BrowserContext>;
  waitForEvent(event: 'console', optionsOrPredicate?: WaitForEventOptions<ConsoleMessage>): Promise<ConsoleMessage>;
  waitForEvent(event: 'pageerror', optionsOrPredicate?: WaitForEventOptions<Error>): Promise<Error>;
  waitForEvent(event: 'dialog', optionsOrPredicate?: WaitForEventOptions<Dialog>): Promise<Dialog>;
  waitForEvent(event: 'request', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: 'response', optionsOrPredicate?: WaitForEventOptions<Response>): Promise<Response>;
  waitForEvent(event: 'requestfinished', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: 'requestfailed', optionsOrPredicate?: WaitForEventOptions<Request>): Promise<Request>;
  waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<unknown>): Promise<unknown>;
  cookies(urls?: string | string[]): Promise<Cookie[]>;
  addCookies(cookies: AddCookieInput[]): Promise<void>;
  clearCookies(options?: {
    name?: string | RegExp;
    domain?: string | RegExp;
    path?: string | RegExp;
  }): Promise<void>;
  /**
   * Grant permissions (all origins, or `options.origin`). Chromium only: on WebKit this throws
   * `UnsupportedByEngine` (WKWebView has no per-context permission API).
   */
  grantPermissions(permissions: string[], options?: { origin?: string }): Promise<void>;
  clearPermissions(): Promise<void>;
  /** Emulates network being offline (`true`) or online (`false`). Chromium only. */
  setOffline(offline: boolean): Promise<void>;
  /** Overrides geolocation for all pages in this context (`null` clears). Chromium only. */
  setGeolocation(geolocation: Geolocation | null): Promise<void>;
  /** Sets or clears HTTP Basic/Digest authentication credentials for all pages in this context. */
  setHTTPCredentials(httpCredentials: HttpCredentials | null): Promise<void>;
  /** Replaces the extra HTTP headers sent with every request in this context. */
  setExtraHTTPHeaders(headers: Record<string, string>): Promise<void>;
  addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void>;
  /** Adds a function called `name` on the `window` object of every frame of every page in this context. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  exposeFunction(name: string, callback: (...args: any[]) => any): Promise<void>;
  /**
   * Adds a function called `name` on the `window` object of every frame of every page in this
   * context, passing `{ context, page, frame }` as the first argument to `callback`.
   */
  exposeBinding(
    name: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    callback: (source: BindingSource, ...args: any[]) => any,
    options?: ExposeBindingOptions
  ): Promise<void>;
  /** Changes the default timeout (ms) for actions and waits on this context and its pages (`0` disables). */
  setDefaultTimeout(timeout: number): void;
  /** Changes the default navigation timeout (ms) for this context and its pages (`0` disables). */
  setDefaultNavigationTimeout(timeout: number): void;
  storageState(options?: StorageStateOptions): Promise<StorageState>;
  /**
   * A raw Chrome DevTools Protocol session attached to `page`'s target. Chromium only: on WebKit
   * this rejects with `UnsupportedByEngine`.
   */
  newCDPSession(page: Page): Promise<CDPSession>;
  close(): Promise<void>;
}

/**
 * A raw Chrome DevTools Protocol session (`browserContext.newCDPSession(page)`). Events are the
 * protocol's (`'Network.requestWillBeSent'`, …); a listener receives the event's params. Events a
 * command produces reach the listeners before that command resolves.
 */
export interface CDPSession {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  send(method: string, params?: Record<string, unknown>): Promise<any>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  on(event: string, listener: (params: any) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  once(event: string, listener: (params: any) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  off(event: string, listener: (params: any) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  addListener(event: string, listener: (params: any) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  removeListener(event: string, listener: (params: any) => void): this;
  removeAllListeners(event?: string): this;
  /** Detaches the session; later `send` calls reject. */
  detach(): Promise<void>;
}

export interface APIResponse {
  status(): number;
  statusText(): string;
  ok(): boolean;
  url(): string;
  headers(): Record<string, string>;
  headersArray(): Array<{ name: string; value: string }>;
  headerValue(name: string): Promise<string | null>;
  headerValues(name: string): Promise<string[]>;
  body(): Promise<BinaryBuffer>;
  text(): Promise<string>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  json(): Promise<any>;
  dispose(): Promise<void>;
}

export interface APIRequestOptions {
  headers?: Record<string, string>;
  data?: unknown;
  /** URL-encoded form body. */
  form?: Record<string, string | number | boolean> | FormData;
  /** multipart/form-data body; a file is `{ name, mimeType, buffer }`. */
  multipart?:
    | FormData
    | Record<string, string | number | boolean | { name: string; mimeType?: string; buffer: Uint8Array }>;
  params?: Record<string, string | number | boolean> | URLSearchParams | string;
  /** `0` returns a redirect response as is; `N` follows at most N redirects and throws beyond. */
  maxRedirects?: number;
  /** Throw when the response status is not 2xx. */
  failOnStatusCode?: boolean;
  /** Request timeout in ms (0: none). */
  timeout?: number;
}

export interface APIRequestContext {
  get(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  head(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  post(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  put(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  patch(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  delete(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  fetch(
    urlOrRequest: string | { url(): string; method(): string; headers(): Record<string, string>; postData(): string | null },
    options?: APIRequestOptions & { method?: string }
  ): Promise<APIResponse>;
  /** Cookies this context holds (for a page's or context's `request`, the browser context's). */
  storageState(options?: StorageStateOptions): Promise<StorageState>;
  /** Later calls fail; responses already read stay usable. */
  dispose(options?: { reason?: string }): Promise<void>;
}

/** Top-level `request` export matching `@playwright/test`'s `APIRequest`. */
export interface APIRequest {
  newContext(options?: APIRequestNewContextOptions): Promise<APIRequestContext>;
}

/** Options of `playwright.request.newContext()`; unset keys come from the test's `use`. */
export interface APIRequestNewContextOptions {
  baseURL?: string;
  extraHTTPHeaders?: Record<string, string>;
  ignoreHTTPSErrors?: boolean;
  storageState?: string | StorageState;
  timeout?: number;
  proxy?: ProxySettings;
  httpCredentials?: HttpCredentials;
  userAgent?: string;
  maxRedirects?: number;
  failOnStatusCode?: boolean;
  clientCertificates?: ClientCertificate[];
}

/** Metadata describing the active matrix cell when running under `playright test --matrix`. */
export interface MatrixCellInfo {
  /** Unique cell identifier (e.g. `'desktop-light-chromium'`). */
  id: string;
  /** Viewport preset name or `<width>x<height>` label (e.g. `'desktop'`, `'mobile'`, `'1440x900'`). */
  viewport: string;
  /** Viewport width in CSS pixels. */
  width: number;
  /** Viewport height in CSS pixels. */
  height: number;
  /** Emulated color scheme for this cell. */
  theme: 'light' | 'dark' | 'no-preference';
  /** Browser engine for this cell. */
  engine: EngineName;
  /** Whether mobile viewport semantics are enabled for this cell. */
  isMobile: boolean;
  /** Whether touch events are enabled for this cell. */
  hasTouch: boolean;
  /** Device pixel ratio for this cell. */
  deviceScaleFactor: number;
  /** Original configured project name when expanding a project from `playright.config`. */
  baseProject?: string | null;
}

/** Second argument of `beforeAll` / `afterAll` hooks (Playwright's `WorkerInfo`). */
export interface WorkerInfo {
  /** Attempt index when invoked as a suite hook. */
  retry?: number;
  project: { name: string; use: PlayRightUseOptions };
  /** Active matrix cell metadata when running under `--matrix`. */
  matrixCell?: MatrixCellInfo;
  workerIndex: number;
  parallelIndex: number;
  config: PlayRightConfig;
}

export interface TestInfoError {
  message?: string;
  stack?: string;
  value?: string;
}

export interface TestInfo {
  /** Stable unique identifier for this test (Playwright-compatible). */
  testId: string;
  /** Elapsed milliseconds, available in afterEach and fixture teardown. */
  duration: number;
  skip(condition?: boolean, description?: string): void;
  fail(condition?: boolean, description?: string): void;
  fixme(condition?: boolean, description?: string): void;
  slow(condition?: boolean, description?: string): void;
  setTimeout(timeout: number): void;
  title: string;
  titlePath: string[];
  file: string;
  line: number;
  column: number;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  fn: (...args: any[]) => any;
  retry: number;
  projectName: string;
  project: { name: string; use: PlayRightUseOptions };
  config: PlayRightConfig;
  /** Active matrix cell metadata when running under `--matrix`. */
  matrixCell?: MatrixCellInfo;
  /** Unique index of the worker process running the test. */
  workerIndex: number;
  /** The worker's slot, between 0 and `workers - 1`. */
  parallelIndex: number;
  /** Which repetition of the test this is under `--repeat-each` / `repeatEach` (from 0). */
  repeatEachIndex: number;
  outputDir: string;
  snapshotDir: string;
  snapshotSuffix: string;
  snapshotPath(...segments: string[]): string;
  /** Milliseconds the current test may run (set by config, `test.setTimeout` or `test.slow`). */
  timeout: number;
  /** Outcome so far; `'passed'` while running unless an error occurs. */
  status?: 'passed' | 'failed' | 'timedOut' | 'skipped' | 'interrupted';
  expectedStatus: 'passed' | 'failed' | 'timedOut' | 'skipped' | 'interrupted';
  error?: TestInfoError;
  errors: TestInfoError[];
  annotations: Array<{ type: string; description?: string }>;
  tags: string[];
  attachments: Array<{ name: string; contentType: string; path?: string; body?: BinaryBuffer }>;
  /** Records a file or a body with the result (written under the test's output directory). */
  attach(name: string, options: { body?: string | BinaryBuffer; contentType?: string; path?: string }): Promise<void>;
  /** A path inside the test's own output directory (created on demand). */
  outputPath(...pathSegments: string[]): string;
}

/** Options of `browser.newContext()`; unset keys come from the test's `use`, as in Playwright. */
export interface NewContextOptions {
  engine?: EngineName;
  /** Default browser type from Playwright `devices[...]` presets (`'chromium'`, `'webkit'`, or `'firefox'`). */
  defaultBrowserType?: 'chromium' | 'webkit' | 'firefox';
  baseURL?: string;
  storageState?: string | StorageState;
  extraHTTPHeaders?: Record<string, string>;
  ignoreHTTPSErrors?: boolean;
  viewport?: { width: number; height: number } | null;
  deviceScaleFactor?: number;
  colorScheme?: 'light' | 'dark' | 'no-preference';
  reducedMotion?: 'reduce' | 'no-preference';
  forcedColors?: 'active' | 'none';
  contrast?: 'no-preference' | 'more';
  locale?: string;
  timezoneId?: string;
  offline?: boolean;
  geolocation?: Geolocation;
  userAgent?: string;
  isMobile?: boolean;
  hasTouch?: boolean;
  httpCredentials?: HttpCredentials;
  javaScriptEnabled?: boolean;
  permissions?: string[];
  acceptDownloads?: boolean;
  proxy?: ProxySettings;
  /** Toggles bypassing page's Content-Security-Policy (Chromium only; WebKit rejects with `UnsupportedByEngine`). */
  bypassCSP?: boolean;
  /** Whether to allow sites to register Service workers (`'allow'` default, or `'block'`). */
  serviceWorkers?: 'allow' | 'block';
  /** If set to `true`, enables strict selectors mode for this context. */
  strictSelectors?: boolean;
  /** Non-empty values on browser contexts reject fail-closed with `UnsupportedByEngine`. */
  clientCertificates?: ClientCertificate[];
  /** Enables video recording for all pages in this context into the specified directory. */
  recordVideo?: RecordVideoOptions;
  /** Record a HAR archive of network traffic for this context. */
  recordHar?: RecordHarOptions;
  /** Default timeout in ms for actions on pages in this context (never caps navigations). */
  actionTimeout?: number;
  /** Default timeout in ms for navigations on pages in this context. */
  navigationTimeout?: number;
}

/**
 * Minimal structural contract for a spawned Node `ChildProcess` returned by `browserServer.process()`,
 * kept self-contained so `@crewkit/playright` declarations typecheck cleanly without `@types/node`.
 */
export interface ChildProcessLike {
  readonly pid?: number;
  readonly exitCode: number | null;
  readonly signalCode: string | null;
  readonly killed: boolean;
  readonly stdout: DownloadReadStream | null;
  readonly stderr: DownloadReadStream | null;
  kill(signal?: string | number): boolean;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  on(event: string | symbol, listener: (...args: any[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  once(event: string | symbol, listener: (...args: any[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  off(event: string | symbol, listener: (...args: any[]) => void): this;
}

/**
 * Structural `AsyncDisposable` contract when `lib` includes `esnext.disposable`, degrading cleanly
 * when compiled without `esnext.disposable` so `dist/index.d.ts` stays self-contained.
 */
export type AsyncDisposableCompat = typeof Symbol extends { readonly asyncDispose: infer S }
  ? S extends symbol
    ? { [K in S]: () => Promise<void> }
    : Record<never, never>
  : Record<never, never>;

/** Handle returned by `browserType.launchServer()`. */
export interface BrowserServer {
  /** WebSocket endpoint URL accepted by `browserType.connect(wsEndpoint)`. */
  wsEndpoint(): string;
  /** The spawned `playrightd` daemon process backing this browser server. */
  process(): ChildProcessLike;
  /** Gracefully shuts down the browser server and its managed browser processes. */
  close(): Promise<void>;
  /** Forcefully terminates the browser server process group (`SIGKILL`). */
  kill(): Promise<void>;
  on(event: 'close', listener: () => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  once(event: 'close', listener: () => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  off(event: 'close', listener: () => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  addListener(event: 'close', listener: () => void | Promise<void>): this;
  addListener(event: string, listener: (...args: unknown[]) => void): this;
  removeListener(event: 'close', listener: () => void | Promise<void>): this;
  removeListener(event: string, listener: (...args: unknown[]) => void): this;
  prependListener(event: 'close', listener: () => void | Promise<void>): this;
  prependListener(event: string, listener: (...args: unknown[]) => void): this;
  removeAllListeners(event?: string): this;
  listenerCount(event: string): number;
}

export interface BrowserType {
  name(): EngineName | 'firefox';
  launch(options?: LaunchOptions): Promise<Browser>;
  launchPersistentContext(
    userDataDir: string,
    options?: LaunchPersistentContextOptions
  ): Promise<BrowserContext>;
  launchServer(options?: LaunchServerOptions): Promise<BrowserServer & AsyncDisposableCompat>;
  connect(wsEndpoint: string, options?: ConnectOptions): Promise<Browser>;
  connect(options: ConnectOptions & { wsEndpoint: string }): Promise<Browser>;
  connectOverCDP(endpointURL: string, options?: ConnectOverCDPOptions): Promise<Browser>;
  connectOverCDP(options: ConnectOverCDPOptions & { wsEndpoint?: string }): Promise<Browser>;
  executablePath(): string;
}

export interface Browser {
  newContext(options?: NewContextOptions): Promise<BrowserContext>;
  newPage(options?: NewContextOptions): Promise<Page>;
  contexts(): BrowserContext[];
  browserType(): BrowserType;
  version(): string;
  isConnected(): boolean;
  close(): Promise<void>;
  on(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  once(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  off(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  addListener(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  addListener(event: string, listener: (...args: unknown[]) => void): this;
  removeListener(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  removeListener(event: string, listener: (...args: unknown[]) => void): this;
  prependListener(event: 'disconnected', listener: (browser: Browser) => void | Promise<void>): this;
  prependListener(event: string, listener: (...args: unknown[]) => void): this;
  removeAllListeners(event?: string): this;
  listenerCount(event: string): number;
  /**
   * Creates a browser-level Chrome DevTools Protocol session (`sessionId: undefined`).
   * Chromium only; rejects with `UnsupportedByEngine` on WebKit.
   */
  newBrowserCDPSession(): Promise<CDPSession>;
  /**
   * Starts Chromium tracing (`Tracing.start`). Chromium only; rejects with `UnsupportedByEngine` on WebKit.
   */
  startTracing(page?: Page, options?: BrowserTracingOptions): Promise<void>;
  /**
   * Stops Chromium tracing (`Tracing.end`), writes to `options.path` if provided, and returns the JSON trace buffer.
   */
  stopTracing(): Promise<BinaryBuffer>;
}

export interface Selectors {
  setTestIdAttribute(attributeName: string): void;
}

/** The `playwright` fixture: the parts a test suite uses. */
export interface PlaywrightFixture {
  chromium: BrowserType;
  webkit: BrowserType;
  firefox: BrowserType;
  request: { newContext(options?: APIRequestNewContextOptions): Promise<APIRequestContext> };
  selectors: Selectors;
}

export interface BuiltinFixtures {
  page: Page;
  context: BrowserContext;
  request: APIRequestContext;
  /** `use.baseURL` of the config / project / `test.use()`, if any. */
  baseURL: string | undefined;
  browserName: EngineName;
  browser: Browser;
  playwright: PlaywrightFixture;
  storageState: string | StorageState | undefined;
  extraHTTPHeaders: Record<string, string> | undefined;
  ignoreHTTPSErrors: boolean | undefined;
  viewport: { width: number; height: number } | null | undefined;
  deviceScaleFactor: number | undefined;
  locale: string | undefined;
  timezoneId: string | undefined;
  colorScheme: 'light' | 'dark' | 'no-preference' | undefined;
  offline: boolean | undefined;
  geolocation: Geolocation | undefined;
  userAgent: string | undefined;
  isMobile: boolean | undefined;
  hasTouch: boolean | undefined;
  httpCredentials: HttpCredentials | undefined;
  javaScriptEnabled: boolean | undefined;
  permissions: string[] | undefined;
  acceptDownloads: boolean | undefined;
  proxy: ProxySettings | undefined;
  recordHar: RecordHarOptions | undefined;
  bypassCSP: boolean | undefined;
  serviceWorkers: 'allow' | 'block' | undefined;
  strictSelectors: boolean | undefined;
  clientCertificates: ClientCertificate[] | undefined;
}

/** Resolved configuration handed to `globalSetup` / `globalTeardown`. */
export type FullConfig = PlayRightConfig;

export interface TestAnnotation {
  type: string;
  description?: string;
}

/** Playwright's `test(title, details, body)` second argument. */
export interface TestDetails {
  tag?: string | string[];
  annotation?: TestAnnotation | TestAnnotation[];
}

/**
 * Node's `Buffer` when `@types/node` is loaded, `Uint8Array` otherwise: these declarations stay
 * self-contained (the values are `Buffer`s at run time).
 */
export type BinaryBuffer = typeof globalThis extends { Buffer: { prototype: infer B } } ? B : Uint8Array;

/**
 * Structural `Map<K, V>` contract returned by `jsHandle.getProperties()`, kept self-contained
 * so declarations typecheck cleanly even without ES2015 lib flags (the runtime value is a `Map`).
 */
export interface PropertyMap<K, V> {
  readonly size: number;
  get(key: K): V | undefined;
  has(key: K): boolean;
  set(key: K, value: V): this;
  delete(key: K): boolean;
  clear(): void;
  forEach(callbackfn: (value: V, key: K, map: PropertyMap<K, V>) => void, thisArg?: any): void;
  keys(): { next(): { value: K; done?: false } | { value: undefined; done: true } };
  values(): { next(): { value: V; done?: false } | { value: undefined; done: true } };
  entries(): { next(): { value: [K, V]; done?: false } | { value: undefined; done: true } };
}

/** The Node `Readable` that `download.createReadStream()` returns, typed without `@types/node`. */
export type DownloadReadStream = {
  pipe(destination: any, options?: { end?: boolean }): any;
  on(event: string | symbol, listener: (...args: any[]) => void): any;
  destroy(error?: Error): any;
};
