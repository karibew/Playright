export type EngineName = 'chromium' | 'webkit';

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
  | { kind: 'test_id'; matcher: StringMatcherPayload }
  | {
      kind: 'filter';
      has_text?: StringMatcherPayload;
      has_not_text?: StringMatcherPayload;
      has?: LocatorChainPayload;
      has_not?: LocatorChainPayload;
    }
  | { kind: 'and'; other: LocatorChainPayload }
  | { kind: 'or'; other: LocatorChainPayload }
  | { kind: 'nth'; index: number }
  | { kind: 'enter_frame' };

export interface LocatorChainPayload {
  steps: LocatorStepPayload[];
}

export interface PlayRightUseOptions {
  baseURL?: string;
  engine?: EngineName;
  as?: string;
  viewport?: { width: number; height: number };
  deviceScaleFactor?: number;
  locale?: string;
  timezoneId?: string;
  colorScheme?: 'light' | 'dark' | 'no-preference';
  /**
   * Only `true` (the default) is supported: a test that sets `false` fails with an explicit
   * message, because running it with scripts on would check nothing.
   */
  javaScriptEnabled?: boolean;
  extraHTTPHeaders?: Record<string, string>;
  actionTimeout?: number;
  navigationTimeout?: number;
  storageState?: string | StorageState;
  settleMode?: 'smart' | 'load' | 'none';
  screenshot?: 'off' | 'on' | 'only-on-failure';
  snapshotDir?: string;
  /** Accepted for Playwright config compatibility; traces are not recorded. */
  trace?: string | Record<string, unknown>;
  /** Accepted for Playwright config compatibility; videos are not recorded. */
  video?: string | Record<string, unknown>;
}

export interface PlayRightProject {
  name: string;
  /** Files this project runs (glob or RegExp against the absolute path). */
  testMatch?: string | RegExp | Array<string | RegExp>;
  /** Files this project skips; wins over `testMatch`. */
  testIgnore?: string | RegExp | Array<string | RegExp>;
  /** Projects that must run, and pass, before this one. */
  dependencies?: string[];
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

export interface PlayRightWebServer {
  command: string;
  url: string;
  reuseExistingServer?: boolean;
  timeout?: number;
}

export interface PlayRightConfig {
  testDir?: string;
  testMatch?: string | RegExp | Array<string | RegExp>;
  testIgnore?: string | RegExp | Array<string | RegExp>;
  /** Module whose default export runs once before all tests (may return a teardown function). */
  globalSetup?: string;
  /** Module whose default export runs once after all tests. */
  globalTeardown?: string;
  /** Directory for failure artifacts (default: `test-results`). */
  outputDir?: string;
  timeout?: number;
  expect?: {
    timeout?: number;
    toMatchScreenshot?: {
      threshold?: number;
      maxDiffPixels?: number;
      maxDiffPixelRatio?: number;
    };
  };
  workers?: number;
  retries?: number;
  fullyParallel?: boolean;
  forbidOnly?: boolean;
  reporter?: ReporterName | ReporterDescription[];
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

export interface ForceTimeoutOptions extends TimeoutOption {
  force?: boolean;
}

export interface ClickOptions extends ForceTimeoutOptions {
  button?: 'left' | 'right' | 'middle';
  clickCount?: number;
}

export interface ScreenshotOptions {
  fullPage?: boolean;
  path?: string;
}

export interface VisualDiffOptions {
  threshold?: number;
  maxDiffPixels?: number;
  maxDiffPixelRatio?: number;
  animations?: 'disabled' | 'allow';
  mask?: Locator[];
  fullPage?: boolean;
}

export interface LocatorFilterOptions {
  hasText?: string | RegExp;
  hasNotText?: string | RegExp;
  has?: Locator;
  hasNot?: Locator;
}

export interface SelectOptionInput {
  label?: string;
  value?: string;
  index?: number;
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

  click(options?: ClickOptions): Promise<void>;
  dblclick(options?: ClickOptions): Promise<void>;
  fill(value: string, options?: TimeoutOption): Promise<void>;
  clear(options?: TimeoutOption): Promise<void>;
  press(key: string, options?: TimeoutOption): Promise<void>;
  pressSequentially(text: string, options?: { delay?: number; timeout?: number }): Promise<void>;
  selectOption(
    values: string | string[] | SelectOptionInput | SelectOptionInput[],
    options?: TimeoutOption
  ): Promise<string[]>;
  check(options?: ForceTimeoutOptions): Promise<void>;
  uncheck(options?: ForceTimeoutOptions): Promise<void>;
  hover(options?: ForceTimeoutOptions): Promise<void>;
  focus(options?: TimeoutOption): Promise<void>;
  scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void>;
  setInputFiles(files: string | string[], options?: TimeoutOption): Promise<void>;

  textContent(options?: TimeoutOption): Promise<string | null>;
  /** The element's accessibility tree as YAML, the form `toMatchAriaSnapshot` templates use. */
  ariaSnapshot(options?: TimeoutOption): Promise<string>;
  innerText(options?: TimeoutOption): Promise<string>;
  inputValue(options?: TimeoutOption): Promise<string>;
  getAttribute(name: string, options?: TimeoutOption): Promise<string | null>;
  isVisible(options?: TimeoutOption): Promise<boolean>;
  isEnabled(options?: TimeoutOption): Promise<boolean>;
  isChecked(options?: TimeoutOption): Promise<boolean>;
  count(): Promise<number>;
  all(): Promise<Locator[]>;
  boundingBox(
    options?: TimeoutOption
  ): Promise<{ x: number; y: number; width: number; height: number } | null>;
  screenshot(options?: ScreenshotOptions): Promise<Uint8Array>;
  dragTo(target: Locator, options?: ForceTimeoutOptions): Promise<void>;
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

export type DialogType = 'alert' | 'confirm' | 'prompt' | 'beforeunload';

/** A message the page wrote to its console, delivered to `page.on('console', …)`. */
export interface ConsoleMessage {
  /** `'log'`, `'info'`, `'debug'`, `'warning'`, `'error'`, or another console method (`'dir'`, `'table'`, `'trace'`, `'assert'`…). */
  type(): string;
  text(): string;
  /** Always empty: argument handles are not available. */
  args(): unknown[];
  /** Source location is not recorded: the URL is empty and the positions are 0. */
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

export interface StorageStateOrigin {
  origin: string;
  localStorage: Array<{ name: string; value: string }>;
}

export interface StorageState {
  cookies: Cookie[];
  origins: StorageStateOrigin[];
}

export interface RouteFulfillOptions {
  status?: number;
  headers?: Record<string, string>;
  contentType?: string;
  body?: string | Uint8Array;
  json?: unknown;
}

export interface Route {
  request(): Request;
  fulfill(options?: RouteFulfillOptions): Promise<void>;
  abort(errorCode?: string): Promise<void>;
  continue(options?: {
    url?: string;
    method?: string;
    headers?: Record<string, string>;
    postData?: string | Uint8Array;
  }): Promise<void>;
}

export interface Request {
  url(): string;
  method(): string;
  headers(): Record<string, string>;
  postData(): string | null;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  postDataJSON(): any;
  resourceType(): string;
}

export interface Response {
  url(): string;
  status(): number;
  ok(): boolean;
  headers(): Record<string, string>;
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
}

export type LoadState = 'load' | 'domcontentloaded' | 'networkidle';

export interface Keyboard {
  press(key: string): Promise<void>;
  type(text: string, options?: { delay?: number }): Promise<void>;
}

export interface Mouse {
  move(x: number, y: number): Promise<void>;
  click(x: number, y: number, options?: { button?: 'left' | 'right' | 'middle'; clickCount?: number }): Promise<void>;
}

export interface Page {
  goto(
    url: string,
    options?: {
      /**
       * `'smart'` (default, also used for `'networkidle'`) waits for the network and the DOM
       * to go quiet. `'load'` waits for the load event; `'domcontentloaded'` / `'commit'` return once the document is interactive.
       */
      waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
      timeout?: number;
    }
  ): Promise<Response | null>;
  /** `waitUntil` is accepted for compatibility; a reload always waits for the page to settle. */
  reload(options?: {
    waitUntil?: 'smart' | 'load' | 'domcontentloaded' | 'commit' | 'networkidle';
    timeout?: number;
  }): Promise<Response | null>;
  /** Shorthand for `page.locator(selector).fill(value)`. */
  fill(selector: string, value: string, options?: TimeoutOption): Promise<void>;
  goBack(options?: TimeoutOption): Promise<Response | null>;
  goForward(options?: TimeoutOption): Promise<Response | null>;
  url(): string;
  title(): Promise<string>;
  content(): Promise<string>;
  setViewportSize(size: { width: number; height: number }): Promise<void>;
  evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
  addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void>;
  waitForURL(
    url: string | RegExp | ((url: URL) => boolean),
    options?: TimeoutOption
  ): Promise<void>;
  waitForTimeout(timeout: number): Promise<void>;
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
    url: string | RegExp,
    handler: (route: Route, request: Request) => Promise<void> | void
  ): Promise<void>;
  unroute(url: string | RegExp): Promise<void>;
  screenshot(options?: ScreenshotOptions): Promise<Uint8Array>;
  on(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  on(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  on(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  on(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  on(event: string, listener: (...args: unknown[]) => void): void;
  once(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  once(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  once(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  once(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  once(event: string, listener: (...args: unknown[]) => void): void;
  off(event: 'dialog', listener: (dialog: Dialog) => void | Promise<void>): void;
  off(event: 'popup', listener: (page: Page) => void | Promise<void>): void;
  off(event: 'console', listener: (message: ConsoleMessage) => void | Promise<void>): void;
  off(event: 'pageerror', listener: (error: Error) => void | Promise<void>): void;
  off(event: string, listener: (...args: unknown[]) => void): void;
  waitForEvent(event: 'popup', options?: TimeoutOption): Promise<Page>;
  waitForEvent(event: 'dialog', options?: TimeoutOption): Promise<Dialog>;
  waitForEvent(event: string, options?: TimeoutOption): Promise<unknown>;
  close(): Promise<void>;
  isClosed(): boolean;
  context(): BrowserContext;

  frameLocator(selector: string): FrameLocator;
  dragAndDrop(source: string, target: string, options?: ForceTimeoutOptions): Promise<void>;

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
}

export interface BrowserContext {
  /** API request context sharing the test's `baseURL` and extra headers. */
  readonly request: APIRequestContext;
  newPage(): Promise<Page>;
  pages(): Page[];
  waitForEvent(event: 'page', options?: TimeoutOption): Promise<Page>;
  cookies(urls?: string | string[]): Promise<Cookie[]>;
  addCookies(cookies: AddCookieInput[]): Promise<void>;
  clearCookies(): Promise<void>;
  addInitScript<Arg = unknown>(
    script: ((arg: Arg) => unknown) | string | { path?: string; content?: string },
    arg?: Arg
  ): Promise<void>;
  storageState(options?: { path?: string }): Promise<StorageState>;
  close(): Promise<void>;
}

export interface APIResponse {
  status(): number;
  ok(): boolean;
  url(): string;
  headers(): Record<string, string>;
  text(): Promise<string>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  json(): Promise<any>;
}

export interface APIRequestOptions {
  headers?: Record<string, string>;
  data?: unknown;
  params?: Record<string, string | number | boolean>;
  /** `0` returns a redirect response as is; `N` follows at most N redirects and throws beyond. */
  maxRedirects?: number;
}

export interface APIRequestContext {
  get(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  post(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  put(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  patch(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  delete(url: string, options?: APIRequestOptions): Promise<APIResponse>;
  fetch(url: string, options?: APIRequestOptions & { method?: string }): Promise<APIResponse>;
}

export interface TestInfo {
  title: string;
  titlePath: string[];
  file: string;
  line: number;
  retry: number;
  projectName: string;
  project: { name: string };
  outputDir: string;
  snapshotPath(...segments: string[]): string;
  /** Milliseconds the current test may run (set by config, `test.setTimeout` or `test.slow`). */
  timeout: number;
}

export interface BuiltinFixtures {
  page: Page;
  context: BrowserContext;
  request: APIRequestContext;
  /** `use.baseURL` of the config / project / `test.use()`, if any. */
  baseURL: string | undefined;
}

/** Resolved configuration handed to `globalSetup` / `globalTeardown`. */
export type FullConfig = PlayRightConfig;
