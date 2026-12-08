# Phase 2 Specification — `@playright/test` Runner & Session-to-Test Recorder (`v0.2`)

**Milestone Target**: Replace `@playwright/test` with a zero-cold-start TypeScript E2E test runner backed by `playrightd`, complete with Playwright-compatible `test`/`expect`/locator APIs, native Rust visual regression testing, agent-readable failure capsules, and automated export from interactive agent explorations (`playright export-test`).

Prerequisites: [ARCHITECTURE.md](../../ARCHITECTURE.md) and [Phase 1 Spec](phase-1-core-daemon-and-agent-cli.md).

---

## 1. Scope & Runner Architecture

### 1.1 Why `@playwright/test` Feels Slow

Every `npx playwright test` invocation typically burns 2–6 seconds before executing test line 1: spawning TypeScript transpilers, initializing Node workers, and cold-booting fresh browser processes per worker.

PlayRight eliminates browser boot overhead completely:

```text
  `playright test` (Rust CLI Coordinator)
         │
         ├── 1. Ensures `playrightd` is warm & reads `playright.config.ts`
         ├── 2. Discovers `*.spec.ts` / `*.test.ts` (glob + `--grep`)
         ├── 3. Spawns N lightweight TS workers (Bun native OR Node `--experimental-strip-types`)
         │        │
         │        └── Each worker opens ONE persistent Unix Socket (`'J'` JSON framing)
         │            to `~/.playright/playrightd.sock` and leases pre-warmed contexts
         │
         └── 4. Aggregates TestResult stream -> Terminal / Agent / JSON / JUnit Reporter
```

### 1.2 Context Lease & Fast Reset Lifecycle

- **Worker Pool**: Defaults to `min(cpu_cores / 2, config.workers)` and respects `playrightd`'s `memory.max_test_contexts` (default `4` concurrent test contexts, independent of idle agent sessions which can hibernate to `COLD`).
- **Context Leasing**: At the start of each `test(...)`, the worker sends `Command::LeaseTestContext { test_id, engine, options, auth_profile }`.
  - `playrightd` allocates a `PREWARMED` isolated `BrowserContext` (already pinned against LRU hibernation for the duration of the test).
  - If `options.as` (auth profile) is set, `playrightd` injects cookies + origin storage in **< 5 ms**.
- **Test Completion**: Worker sends `Command::ReleaseTestContext { lease_id, failed }`. If `failed == true`, `playrightd` retains the final annotated WebP screenshot and telemetry delta before disposing the context.
- **Startup Budget**: Total overhead from typing `playright test auth.spec.ts` to running the first `page.goto()` is **< 50 ms**.

---

## 2. TypeScript SDK Contract (`packages/test`)

`@playright/test` intentionally mirrors `@playwright/test` semantics (`~95%+` surface compatibility for real-world E2E suites) so existing tests migrate by changing only the import statement—and coding agents leverage existing Playwright training priors without API confusion.

### 2.1 Configuration (`playright.config.ts`)

```ts
export type EngineName = 'chromium' | 'webkit';

export interface PlayRightUseOptions {
  baseURL?: string;
  engine?: EngineName;
  as?: string;                        // Saved PlayRight auth profile name
  viewport?: { width: number; height: number };
  deviceScaleFactor?: number;
  locale?: string;
  timezoneId?: string;
  colorScheme?: 'light' | 'dark' | 'no-preference';
  extraHTTPHeaders?: Record<string, string>;
  actionTimeout?: number;             // Default: 5000 ms
  navigationTimeout?: number;         // Default: 15000 ms
  settleMode?: 'smart' | 'load' | 'none';
  screenshot?: 'off' | 'on' | 'only-on-failure';
  snapshotDir?: string;               // Default: '__screenshots__'
}

export interface PlayRightProject {
  name: string;
  testMatch?: string | RegExp | Array<string | RegExp>;
  use?: PlayRightUseOptions;
}

export interface PlayRightConfig {
  testDir?: string;                   // Default: './tests' or './e2e'
  testMatch?: string | string[];      // Default: ['**/*.spec.ts', '**/*.test.ts']
  timeout?: number;                   // Per-test timeout, default: 30000 ms
  expect?: {
    timeout?: number;                 // Default: 5000 ms
    toMatchScreenshot?: {
      threshold?: number;             // Pixel YIQ delta 0..1, default: 0.1
      maxDiffPixels?: number;
      maxDiffPixelRatio?: number;
    };
  };
  workers?: number;
  retries?: number;
  fullyParallel?: boolean;
  reporter?: 'terminal' | 'agent' | 'json' | 'junit' | Array<'terminal' | 'agent' | 'json' | 'junit'>;
  webServer?: {
    command: string;
    url: string;
    reuseExistingServer?: boolean;    // Default: true (detects local Next/Vite already up!)
    timeout?: number;
  };
  use?: PlayRightUseOptions;
  projects?: PlayRightProject[];
}

export function defineConfig(config: PlayRightConfig): PlayRightConfig;
```

### 2.2 Test Lifecycle & Fixtures

```ts
export interface BuiltinFixtures {
  page: Page;
  context: BrowserContext;
  request: APIRequestContext;
}

export interface TestType<Fixtures = BuiltinFixtures> {
  (title: string, fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void): void;
  describe(title: string, fn: () => void): void;
  beforeAll(fn: (fixtures: Omit<Fixtures, 'page' | 'context'>) => Promise<void> | void): void;
  afterAll(fn: (fixtures: Omit<Fixtures, 'page' | 'context'>) => Promise<void> | void): void;
  beforeEach(fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void): void;
  afterEach(fn: (fixtures: Fixtures, testInfo: TestInfo) => Promise<void> | void): void;
  skip: TestType<Fixtures> & ((condition?: boolean, reason?: string) => void);
  only: TestType<Fixtures>;
  fixme: TestType<Fixtures>;
  step<T>(title: string, body: () => Promise<T>): Promise<T>;
  use(options: PlayRightUseOptions): void;
  extend<Custom extends Record<string, unknown>>(
    fixtures: FixtureDefinitions<Fixtures, Custom>
  ): TestType<Fixtures & Custom>;
}

export const test: TestType<BuiltinFixtures>;
```

### 2.3 Core `Page`, `BrowserContext`, `Locator`, and `APIRequestContext` Surfaces

```ts
export interface Locator {
  // Chaining & Filtering (pure immutable AST descriptors; zero IPC until executed!)
  locator(selector: string, options?: LocatorFilterOptions): Locator;
  getByRole(role: AriaRole, options?: ByRoleOptions): Locator;
  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator;
  getByTestId(testId: string | RegExp): Locator;
  filter(options: { hasText?: string | RegExp; hasNotText?: string | RegExp; has?: Locator; hasNot?: Locator }): Locator;
  and(other: Locator): Locator;
  or(other: Locator): Locator;
  first(): Locator;
  last(): Locator;
  nth(index: number): Locator;

  // Actions (routed through playrightd actionability + smart settle)
  click(options?: ClickOptions): Promise<void>;
  dblclick(options?: ClickOptions): Promise<void>;
  fill(value: string, options?: TimeoutOption): Promise<void>;
  clear(options?: TimeoutOption): Promise<void>;
  press(key: string, options?: TimeoutOption): Promise<void>;
  pressSequentially(text: string, options?: { delay?: number; timeout?: number }): Promise<void>;
  selectOption(values: string | string[] | { label?: string; value?: string; index?: number }): Promise<string[]>;
  check(options?: ForceTimeoutOptions): Promise<void>;
  uncheck(options?: ForceTimeoutOptions): Promise<void>;
  hover(options?: ForceTimeoutOptions): Promise<void>;
  focus(options?: TimeoutOption): Promise<void>;
  scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void>;
  setInputFiles(files: string | string[]): Promise<void>;

  // Reads
  textContent(options?: TimeoutOption): Promise<string | null>;
  innerText(options?: TimeoutOption): Promise<string>;
  inputValue(options?: TimeoutOption): Promise<string>;
  getAttribute(name: string, options?: TimeoutOption): Promise<string | null>;
  isVisible(options?: TimeoutOption): Promise<boolean>;
  isEnabled(options?: TimeoutOption): Promise<boolean>;
  isChecked(options?: TimeoutOption): Promise<boolean>;
  count(): Promise<number>;
  all(): Promise<Locator[]>;
  boundingBox(options?: TimeoutOption): Promise<{ x: number; y: number; width: number; height: number } | null>;
  screenshot(options?: ScreenshotOptions): Promise<Buffer>;
}

export interface Page {
  goto(url: string, options?: { waitUntil?: 'smart' | 'load' | 'domcontentloaded'; timeout?: number }): Promise<Response | null>;
  reload(options?: { waitUntil?: 'smart' | 'load'; timeout?: number }): Promise<Response | null>;
  goBack(options?: TimeoutOption): Promise<Response | null>;
  url(): string;
  title(): Promise<string>;
  content(): Promise<string>;
  setViewportSize(size: { width: number; height: number }): Promise<void>;
  evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
  waitForURL(url: string | RegExp | ((url: URL) => boolean), options?: TimeoutOption): Promise<void>;
  waitForResponse(predicate: string | RegExp | ((res: Response) => boolean), options?: TimeoutOption): Promise<Response>;
  route(url: string | RegExp, handler: (route: Route, request: Request) => Promise<void> | void): Promise<void>;
  unroute(url: string | RegExp): Promise<void>;
  screenshot(options?: ScreenshotOptions): Promise<Buffer>;
  on(event: 'console' | 'pageerror' | 'requestfailed' | 'response' | 'dialog', listener: (...args: any[]) => void): void;

  // Locator constructors (identical to Locator)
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
```

### 2.4 Web-First & Generic `expect(...)` API

```ts
export interface LocatorAssertions {
  readonly not: LocatorAssertions;
  toBeVisible(options?: TimeoutOption): Promise<void>;
  toBeHidden(options?: TimeoutOption): Promise<void>;
  toBeEnabled(options?: TimeoutOption): Promise<void>;
  toBeDisabled(options?: TimeoutOption): Promise<void>;
  toBeChecked(options?: { checked?: boolean; timeout?: number }): Promise<void>;
  toBeFocused(options?: TimeoutOption): Promise<void>;
  toHaveText(expected: string | RegExp | Array<string | RegExp>, options?: { useInnerText?: boolean; ignoreCase?: boolean; timeout?: number }): Promise<void>;
  toContainText(expected: string | RegExp | Array<string | RegExp>, options?: { ignoreCase?: boolean; timeout?: number }): Promise<void>;
  toHaveValue(value: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveAttribute(name: string, value: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveClass(expected: string | RegExp | Array<string | RegExp>, options?: TimeoutOption): Promise<void>;
  toHaveCount(count: number, options?: TimeoutOption): Promise<void>;
  toMatchScreenshot(name: string, options?: VisualDiffOptions): Promise<void>;
}

export interface PageAssertions {
  readonly not: PageAssertions;
  toHaveURL(urlOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  toHaveTitle(titleOrRegExp: string | RegExp, options?: TimeoutOption): Promise<void>;
  toMatchScreenshot(name: string, options?: VisualDiffOptions): Promise<void>;
}
```

Plus standard synchronous matchers (`toBe`, `toEqual`, `toStrictEqual`, `toContain`, `toMatch`, `toBeTruthy`, `toBeDefined`, `toHaveLength`, `toThrow`, etc.) so suites have **zero external assertion dependency**.

---

## 3. Server-Side Locator & Mutation-Driven Assertion Engine

Playwright normally orchestrates polling loops from Node.js, triggering dozens of JSON-RPC round-trips over CDP while waiting for a spinner to disappear or text to update. PlayRight moves the entire AST evaluation and retry loop **into `playrightd` and the in-page observer**.

### 3.1 Immutable `LocatorChain` AST

Every `.getByRole().filter().nth()` builds a pure JSON-serializable chain:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocatorChain {
    pub steps: Vec<LocatorStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocatorStep {
    Css { selector: String },
    XPath { expression: String },
    Role { role: String, name: Option<StringMatcher>, exact: bool, checked: Option<bool>, disabled: Option<bool> },
    Text { matcher: StringMatcher, exact: bool },
    Label { matcher: StringMatcher, exact: bool },
    Placeholder { matcher: StringMatcher, exact: bool },
    AltText { matcher: StringMatcher, exact: bool },
    Title { matcher: StringMatcher, exact: bool },
    TestId { matcher: StringMatcher },
    Filter { has_text: Option<StringMatcher>, has_not_text: Option<StringMatcher>, has: Option<Box<LocatorChain>>, has_not: Option<Box<LocatorChain>> },
    And { other: Box<LocatorChain> },
    Or { other: Box<LocatorChain> },
    Nth { index: i32 }, // 0 = first, -1 = last
}
```

### 3.2 Zero-Polling `MutationObserver` Assertion Wait

When `@playright/test` executes `await expect(page.getByText('Payment confirmed')).toBeVisible()`:
1. The TypeScript worker sends **1 single IPC call**: `Command::AssertLocator { lease_id, locator, assertion: ExpectKind::ToBeVisible, negate: false, timeout_ms: 5000 }`.
2. Inside the page runtime, `playrightd` registers an injected **event-driven wait handle**:
   - Evaluates the `LocatorChain` immediately. If satisfied, returns in **< 2 ms**.
   - Otherwise, attaches a `MutationObserver` + `requestAnimationFrame` coalescer that re-evaluates *immediately on DOM mutations* (plus a low-overhead 150ms fallback timer for CSS transitions/pseudo-state changes).
   - Enforces **strict mode**: if a non-`toHaveCount` assertion or action matches `> 1` elements without `.first()` / `.nth()`, immediately fails with `ErrorCode::StrictModeViolation` listing the matched descriptions.
3. On timeout, `playrightd` captures a failure screenshot, computes top 3 fuzzy `near_matches` on the current DOM, pulls `telemetry_delta`, and returns a rich `RpcError`—still in **1 IPC round-trip**.

---

## 4. Native Rust Visual Regression Engine (`toMatchScreenshot`)

Implemented in `crates/playright-vision` (zero Chromium pixel-reading overhead, zero Node `pixelmatch`/`sharp` dependencies):

1. **Baseline Storage Convention**:
   - Stored relative to spec file: `<spec_dir>/__screenshots__/<spec_filename>/<engine>-<snapshot_name>.webp` (e.g., `checkout.spec.ts` + `chromium-cart-summary.webp`).
   - Run `playright test --update-snapshots` (or `-u`) to create/overwrite baselines.
2. **Pre-Capture Stabilization**:
   - Awaits `document.fonts.ready`.
   - Optionally freezes CSS animations & transitions at their end state (`animations: 'disabled'`, default) via an injected stylesheet setting `animation-duration: 0s !important; transition-duration: 0s !important`.
   - Applies solid `#FF00FF` mask boxes over bounding rects of any `mask: Locator[]` elements (e.g., timestamps, avatar initials, live counters).
3. **Perceptual YIQ Pixel Diff + Anti-Aliasing Filter**:
   - Decodes baseline `.webp` and current capture to RGBA8 buffers. If dimensions mismatch, optionally fails immediately with dimension mismatch report.
   - Uses Kotsarenko & Ramos YIQ NTSC luminance/chrominance distance per pixel ($\Delta E_{YIQ}$ normalized to `[0, 1]`, compared against `threshold`, default `0.1`).
   - Runs an anti-aliasing neighborhood detector (ignoring 1-pixel font subpixel antialiasing differences when `ignoreAntialiasing: true`).
   - Fails if `diff_pixels > maxDiffPixels` or `(diff_pixels / total_pixels) > maxDiffPixelRatio`.
4. **Diff Artifact Output**:
   - Saves 3 compact WebP files under `test-results/<test_slug>/`: `expected.webp`, `actual.webp`, and `diff.webp` (highlighting mismatched pixels in bright crimson `#EF4444` over dimmed actual frame) in **< 10 ms**.

---

## 5. Agent-Readable Failure Capsules & Reporters

When a human runs `playright test`, they want a fast clean summary (`terminal`). When an AI coding agent runs `playright test` inside a session (or `--reporter=agent`), PlayRight auto-emits an **Agent Failure Capsule** designed so the agent fixes the app or test bug in a single turn without writing `console.log` debugging scripts:

```text
FAIL  tests/checkout.spec.ts:24:5 › applies promo code and charges card [chromium] (612ms)
  Error: expect(locator).toHaveText("Total: $39.00") failed (timeout 5000ms)
    Locator: getByTestId("order-total")
    Expected: "Total: $39.00"
    Received: "Total: $49.00"

  Near Matches on Page (if locator missed):
    1. [testid="cart-total"] "Subtotal: $49.00"
    2. [role="status"] "Promo code SAVE20 failed to apply"

  Visual Evidence:
    Failure Snapshot (SoM): test-results/checkout-applies-promo-code/failure-som.webp

  Telemetry Window (last 5 events before failure):
    [network] HTTP 422 POST http://localhost:3000/api/promo -> {"error":"COUPON_EXPIRED"}
    [console.error] CouponService.ts:31 Uncaught CouponError: COUPON_EXPIRED

  Re-run single test:
    playright test tests/checkout.spec.ts:24
```

Additional supported reporters:
- `terminal` (streaming spec dots/tree + concise summary + total time + peak daemon RSS).
- `json` (`test-results/results.json`).
- `junit` (`test-results/junit.xml` for GitHub Actions / GitLab CI).

---

## 6. Interactive Session $\rightarrow$ E2E Test Recorder (`playright export-test`)

Bridges the gap between **agent exploratory QA** and **permanent regression suites**.

### 6.1 Rich `ActionLog` Inside `playrightd`

Whenever any session executes interactive commands (`open`, `click`, `fill`, `select`, `check`, `press`, `upload`, `wait`), `playrightd` records an entry in the session's `ActionLog` alongside a **resilient selector rank tuple** computed on the target element *before* dispatching the action:

1. `getByTestId(id)` (if `[data-testid]` is present and unique on page)
2. `getByRole(role, { name })` (if WAI-ARIA role + accessible name uniquely resolves `count == 1`)
3. `getByLabel(label)` (for form controls with unique `<label>`)
4. `getByPlaceholder(placeholder)` (if unique)
5. `getByText(text)` (if short & unique)
6. Minimal stable CSS selector fallback (ignoring hashed Tailwind/CSS-module utility noise where possible).

### 6.2 `playright export-test` Compilation & Pruning Passes

Command:
```bash
playright export-test tests/checkout.spec.ts [--session <id>] [--name "completes checkout"] [--assertions]
```

Compilation pipeline inside `playrightd`:
1. **Collapse Redundant Explorations**:
   - Deduplicate consecutive `fill` steps on the same target (keeping final value).
   - Drop exploratory `snap`, `scroll`, and pure misclick steps that triggered an error or were immediately followed by `back` / different route.
2. **Auth Profile Lifting**:
   - If the session started via `--as <profile>`, emit `test.use({ as: '<profile>' });` at the top of the file.
3. **Auto-Inserted Web-First Assertions (`--assertions`, default on)**:
   - Whenever an action caused a URL change, emit `await expect(page).toHaveURL(...)`.
   - At the final state of the flow, inspect visible headings/status banners or the target of the final `wait` and emit `await expect(page.getByRole(...)).toBeVisible()`.
4. **Clean TypeScript Output**:
   ```ts
   import { test, expect } from '@playright/test';

   test.use({ as: 'customer' });

   test('completes checkout', async ({ page }) => {
     await page.goto('/cart');
     await page.getByRole('button', { name: 'Checkout' }).click();
     await expect(page).toHaveURL(/\/checkout/);

     await page.getByLabel('Promo code').fill('SAVE20');
     await page.getByRole('button', { name: 'Apply' }).click();
     await page.getByRole('button', { name: 'Pay $39.00' }).click();

     await expect(page.getByRole('heading', { name: 'Order Confirmed' })).toBeVisible();
   });
   ```

Also includes `playright record <url> -o tests/flow.spec.ts` for interactive headful human recording that maps clicks/inputs directly into the same `ActionLog` generator.

---

## 7. Phase 2 Acceptance Criteria & Benchmarks

1. **Zero-Cold-Start Speedup**: Running a 20-test parallel E2E suite (Next.js app with auth, forms, modals, and assertions) via `playright test --workers=4` executes **>= 2.5x faster** than `npx playwright test --workers=4`, with runner startup overhead **< 50 ms**.
2. **Drop-In Migration Compatibility**: Take a real-world Playwright `.spec.ts` suite exercising `getByRole`, `getByLabel`, `getByTestId`, `filter({ hasText })`, `expect().toHaveText`, `expect().toHaveURL`, `page.route()` request interception, and `test.use({ baseURL })`; change only the import to `@playright/test` and pass 100%.
3. **Peak Memory Under Parallel Load**: 4 parallel test workers + 8 background hibernated agent sessions running simultaneously stay under **< 700 MB total RSS**.
4. **Native Visual Diff Speed & Accuracy**: `toMatchScreenshot` detects a 2px CSS color/margin regression on 1280×800 while passing subpixel anti-aliased renders in **< 15 ms**.
5. **Round-Trip Session Export**: Run an interactive 6-step agent session via CLI (`open --as` + `do` + `click`), run `playright export-test out.spec.ts`, and execute `playright test out.spec.ts` directly with **zero manual edits** and a passing result.
