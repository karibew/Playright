---
title: SDK API Reference
description: Complete @crewkit/playright SDK guide covering Locators, Assertions, Quality Gates, Matrix, Mock Vault, Frames, Network/HAR, WebSockets, Handles, Bindings, Tracing, Video, and Browser Launch APIs.
navOrder: 5
---

# SDK API Reference (`@crewkit/playright`)

`@crewkit/playright` exports `test`, `expect`, `defineConfig`, `devices`, `mergeTests`, `mergeExpects`, and `secret`, backed by `playrightd` over length-prefixed JSON on a local Unix socket.

## Locators

Locators compile to an in-daemon AST evaluated directly inside Chromium CDP and native macOS `WKWebView` with automatic Shadow DOM piercing, strict mode checks, and 6-step actionability.

```ts
// Semantic & CSS locators
const submit = page.getByRole('button', { name: 'Checkout', exact: true });
const email = page.getByLabel('Email');
const card = page.getByTestId('summary-card'); // customize via use.testIdAttribute or selectors.setTestIdAttribute()

// Chaining, filtering, and boolean combinators
const activeRow = page
  .getByRole('row')
  .filter({ hasText: 'Pro Plan', hasNot: page.getByText('Cancelled') })
  .first();

const confirm = page.getByRole('button', { name: 'Confirm' }).or(page.getByRole('button', { name: 'Pay' }));
```

### Supported Locator Methods

- **Queries**: `locator()`, `getByRole()`, `getByText()`, `getByLabel()`, `getByPlaceholder()`, `getByAltText()`, `getByTitle()`, `getByTestId()`, `filter({ has, hasNot, hasText, hasNotText })`, `and()`, `or()`, `first()`, `last()`, `nth()`, `count()`, `all()`.
- **Actions**: `click()`, `dblclick()`, `fill()`, `clear()`, `press()`, `pressSequentially()`, `selectOption()`, `check()`, `uncheck()`, `setChecked()`, `hover()`, `focus()`, `blur()`, `tap()`, `selectText()`, `highlight()`, `scrollIntoViewIfNeeded()`, `setInputFiles()`, `dragTo()`.
- **Reads & State**: `waitFor({ state, timeout })`, `textContent()`, `innerText()`, `innerHTML()`, `allTextContents()`, `allInnerTexts()`, `inputValue()`, `getAttribute()`, `ariaSnapshot()`, `boundingBox()`, `screenshot()`, `isVisible()`, `isHidden()`, `isEnabled()`, `isDisabled()`, `isEditable()`, `isChecked()`.
- **Evaluation & Handles**: `evaluate()`, `evaluateAll()`, `evaluateHandle()`, `elementHandle()`, `elementHandles()`, `contentFrame()`.
- **Overlay Auto-Dismissal**: `page.addLocatorHandler(locator, handler, { noWaitAfter, times })` and `page.removeLocatorHandler(locator)`.

## Assertions (`expect`)

Web-first assertions use in-page `MutationObserver` waits inside the daemon instead of Node polling loops.

### Web-First & WAI-ARIA Matchers

`toBeVisible`, `toBeHidden`, `toBeEnabled`, `toBeDisabled`, `toBeChecked`, `toBeFocused`, `toBeEmpty`, `toBeAttached`, `toBeEditable`, `toBeInViewport`, `toHaveText` (string, regex, or array), `toContainText`, `toHaveValue`, `toHaveValues`, `toHaveAttribute`, `toHaveClass`, `toHaveCount`, `toHaveId`, `toHaveCSS`, `toHaveJSProperty`, `toHaveRole`, `toHaveAccessibleName`, `toHaveAccessibleDescription`, `toHaveAccessibleErrorMessage`, `toHaveURL`, `toHaveTitle`, `toBeOK`.

### ARIA Snapshots (`toMatchAriaSnapshot`)

Supports inline YAML 1.2 templates and `.aria.yml` snapshot files (preserving `/regex/` patterns under `-u`):

```ts
await expect(page.getByRole('navigation')).toMatchAriaSnapshot(`
  - navigation:
    - link "Docs"
    - link /Pricing \\$\\d+/
`);

// Or compare against a stored .aria.yml snapshot file
await expect(page.getByRole('main')).toMatchAriaSnapshot({ name: 'dashboard.aria.yml' });
```

### Visual Diffs (`toHaveScreenshot` / `toMatchScreenshot`)

Computed natively in Rust via a YIQ perceptual diff + anti-aliasing filter:

```ts
await expect(page).toHaveScreenshot('checkout.png', {
  fullPage: true,
  animations: 'disabled',
  mask: [page.getByTestId('timestamp')],
  maxDiffPixelRatio: 0.01,
});
```

On the first run with no baseline, PlayRight writes the baseline image and fails the test (matching Playwright); pass `-u` / `--update-snapshots` to accept baselines, or run `playright review` to inspect, accept, reject, or undo visual diffs interactively.

### Built-In Quality Gates (`toPassAccessibilityAudit`, `toMeetPerformanceBudget`, `toPassSecurityAudit`)

Zero-dependency, dual-engine (Chromium + macOS WebKit) production quality assertions:

```ts
// 16 deterministic WCAG 2.1 rules (pierces open Shadow DOM, strict-CSP safe)
await expect(page).toPassAccessibilityAudit({ standard: 'wcag21aa', maxViolations: 0 });
await expect(page.getByRole('main')).toPassAccessibilityAudit({ disableRules: ['color-contrast'] });

// Navigation/Paint Timing, buffered LCP, Core Web Vitals CLS, transfer/script budgets
await expect(page).toMeetPerformanceBudget({
  lcpMs: 2500,
  cls: 0.1,
  ttfbMs: 800,
  totalTransferBytes: 1_500_000,
});

// 8 passive security & privacy checks (storage/URL secrets, mixed content, cookies, etc.)
await expect(page).toPassSecurityAudit({ allowThirdParty: ['cdn.acme.dev'] });
```

You can also enable automatic post-test audits across a suite via `playright test --audit=all` or `use: { audit: { gates: ['a11y', 'perf', 'security'], mode: 'fail' } }` in `playright.config.ts`.

### Cross-Viewport & Theme Matrix (`testInfo.matrixCell`)

When running under `playright test --matrix[=<spec>]`, workers automatically apply each cell's `viewport`, `colorScheme`, `engine`, `isMobile`, `hasTouch`, and `deviceScaleFactor`, expose `testInfo.matrixCell` / `workerInfo.matrixCell` (and `PLAYRIGHT_MATRIX_{CELL,VIEWPORT,THEME,ENGINE}` env vars), and generate collision-free matrix screenshot baselines grouped in `playright review`.

### Deterministic Network Mock Vault (`use.mock`)

Record and replay API traffic per test into atomic `0600` `.playright/mocks/<slug>-<hash8>.mock.json` vaults with UUID/timestamp/port canonicalization, FIFO replay, and automatic URL/header/body secret redaction:

```ts
// In playright.config.ts (or pass --mock=record|replay|auto|off on the CLI)
export default defineConfig({
  use: {
    mock: { mode: 'auto', dir: '.playright/mocks' },
  },
});
```

Verify recorded vaults contain zero unredacted credentials with `playright mock verify`.

### Custom Matchers, Soft Assertions & Polling

```ts
import { expect as baseExpect, mergeExpects } from '@crewkit/playright';

const customExpect = baseExpect.extend({
  async toHavePrice(locator, expected: string) {
    const text = (await locator.textContent())?.trim();
    const pass = text === expected;
    return {
      pass,
      message: () => `Expected price ${expected}, received ${text}`,
    };
  },
});

const expect = mergeExpects(baseExpect, customExpect);

// Soft assertions accumulate all failures before failing the test
await expect.soft(page.getByTestId('subtotal')).toHaveText('$39.00');
await expect.poll(async () => (await page.request.get('/api/status')).status()).toBe(200);
await expect(async () => {
  expect(await page.title()).toContain('Ready');
}).toPass({ timeout: 5000, intervals: [100, 250, 500] });
```

## Frames & Cross-Origin Iframes

PlayRight tracks main frames, same-origin iframes, and cross-origin iframes (CDP OOPIF targets on Chromium; isolated-world `WKFrameInfo` on WebKit, including nested `parentFrame()` chains at depth >= 2):

```ts
// Declarative FrameLocator (supports arbitrary nesting)
const checkoutFrame = page.frameLocator('#payment-iframe').frameLocator('#card-frame');
await checkoutFrame.getByLabel('Card number').fill('4242');

// Imperative Frame API & live lifecycle events
page.on('frameattached', (frame) => console.log('attached:', frame.url()));
page.on('framenavigated', (frame) => console.log('navigated:', frame.url()));
page.on('framedetached', (frame) => console.log('detached:', frame.name()));

const frame = page.frame({ url: /stripe/ });
if (frame && !frame.isDetached()) {
  const title = await frame.title();
  const parent = frame.parentFrame();
  const children = frame.childFrames();
  await frame.evaluate(() => document.readyState);
}
```

## Network Interception & HAR (`routeFromHAR`, `recordHar`)

### HTTP Routing (`page.route` / `context.route`)

```ts
await page.route('**/api/cart', async (route) => {
  const response = await route.fetch();
  const data = await response.json();
  data.discount = 20;
  await route.fulfill({ response, json: data });
});

// Other actions: route.abort(), route.continue({ headers }), route.fallback()
```

### HAR Replay & Recording

Zero-dependency HAR 1.2 support for both `.har` and `.zip` archives with zip-slip protection, sequential replay, query/POST-body/header matching, and redirect-cycle guards:

```ts
// Replay recorded traffic (abort or fallback when missing)
await page.routeFromHAR('fixtures/api.har', {
  url: '**/api/**',
  notFound: 'fallback',
});

// Record live traffic into a HAR archive
await context.routeFromHAR('fixtures/api.zip', {
  url: '**/api/**',
  update: true,
  updateMode: 'minimal',
  updateContent: 'attach',
});

// Or record an entire context via config / browser.newContext()
const ctx = await browser.newContext({
  recordHar: { path: 'test-results/session.har', mode: 'full', content: 'embed' },
});
```

## WebSocket Interception (`routeWebSocket`)

Intercept, mock, or proxy WebSocket connections on both Chromium and WebKit (supports string and binary `Buffer`/`ArrayBuffer` frames, LIFO priority, and a pure-Node RFC 6455 upstream client):

```ts
await page.routeWebSocket('wss://api.acme.dev/realtime', (ws) => {
  const server = ws.connectToServer();

  ws.onMessage((message) => {
    if (message === 'ping') {
      ws.send('pong'); // reply directly without hitting server
    } else {
      server.send(message);
    }
  });

  server.onMessage((message) => {
    ws.send(message);
  });
});
```

## Remote Handles (`JSHandle`, `ElementHandle`) & Selectors

Full remote handle lifecycle across Chromium (CDP) and WebKit (per-page unguessable non-configurable registry with 2048-handle cap and automatic cleanup on navigation/dispose). Handles can be passed directly or nested inside objects/arrays to `evaluate()` and `evaluateHandle()`:

```ts
const stateHandle = await page.evaluateHandle(() => window.__APP_STATE__);
const userHandle = await stateHandle.getProperty('user');
const user = await userHandle.jsonValue();

// Pass handles back into page evaluation (direct or nested)
const greeting = await page.evaluate(({ u }) => `Hello ${u.name}`, { u: userHandle });
await stateHandle.dispose();

// ElementHandle & legacy selector helpers on page and frame
const btn = await page.waitForSelector('button.primary', { state: 'visible' });
if (btn) {
  const box = await btn.boundingBox();
  await btn.click();
  await btn.dispose();
}
const count = await page.$$eval('li.item', (els) => els.length);
const firstText = await page.$eval('li.item', (el) => el.textContent);
```

## Host Functions (`exposeFunction` / `exposeBinding`)

Expose Node/Bun callbacks onto `window` across every frame (including OOPIFs and popups) on both `page` and `context`:

```ts
// Plain function
await page.exposeFunction('sha256', async (text: string) => computeHash(text));

// Binding with { context, page, frame } source and optional { handle: true }
await context.exposeBinding(
  'inspectElement',
  async ({ page, frame }, elementHandle) => {
    const tag = await elementHandle.evaluate((el: Element) => el.tagName);
    await elementHandle.dispose();
    return `${frame.url()} -> ${tag}`;
  },
  { handle: true }
);
```

## Tracing (`use.trace` & `context.tracing`)

PlayRight writes Playwright Trace Viewer v7 `.zip` archives with automatic secret redaction and bounded resource/frame caps:

```ts
// In playright.config.ts
export default defineConfig({
  use: {
    trace: {
      mode: 'retain-on-failure', // 'off' | 'on' | 'retain-on-failure' | 'on-first-retry' | 'on-all-retries' | 'retain-on-first-failure'
      screenshots: true,
      snapshots: true,
      sources: true,
    },
  },
});

// Or programmatically via context.tracing
await context.tracing.start({ screenshots: true, snapshots: true, sources: true });
await context.tracing.group('Checkout Flow');
await page.goto('/checkout');
await context.tracing.groupEnd();
await context.tracing.stop({ path: 'test-results/checkout-trace.zip' });
```

Inspect any archive locally with `playright show-trace test-results/checkout-trace.zip`, which includes a frame-by-frame **Time-Travel Scrubber** (synchronized screenshot, locator highlight box, DOM/ARIA, console, network) and a 1-click redacted **"Copy Prompt for AI"** exporter.

## Video Recording (`use.video`, `recordVideo` & `page.video()`)

Records `.webm` videos across Chromium (CDP screencast) and WebKit (periodic snapshot capture), using `ffmpeg` (VP8) when available with a zero-dependency pure-Rust EBML/WebM fallback:

```ts
// In playright.config.ts
export default defineConfig({
  use: {
    video: {
      mode: 'retain-on-failure', // 'off' | 'on' | 'retain-on-failure' | 'on-first-retry' | 'on-all-retries'
      size: { width: 1280, height: 720 },
    },
  },
});

// Or per context + page.video() API
const ctx = await browser.newContext({ recordVideo: { dir: 'videos/', size: { width: 1280, height: 720 } } });
const page = await ctx.newPage();
await page.goto('/demo');
await page.close();
const videoPath = await page.video()?.path();
await page.video()?.saveAs('artifacts/demo.webm');
```

Retained videos are automatically attached to `testInfo` and rendered inline in the HTML reporter.

## Browser Launch APIs & CDP (`use.channel`, `use.launchOptions`, `newBrowserCDPSession`, `startTracing`)

Supported on Chromium (WebKit rejects browser-level CDP/tracing with `UnsupportedByEngine`):

```ts
// playright.config.ts
export default defineConfig({
  use: {
    channel: 'chrome', // 'chrome' | 'chrome-beta' | 'chrome-dev' | 'chrome-canary' | 'msedge' | 'msedge-beta' | 'msedge-dev' | 'msedge-canary' | 'chromium' | 'chromium-headless-shell'
    launchOptions: {
      args: ['--disable-web-security'],
      ignoreDefaultArgs: ['--mute-audio'],
      devtools: false,
      slowMo: 50,
      env: { MY_FLAG: '1' },
      proxy: { server: 'http://127.0.0.1:8080', bypass: 'localhost' },
      timeout: 30_000,
    },
  },
});

// Browser-level CDP session & Chrome performance tracing
const cdp = await browser.newBrowserCDPSession();
const version = await cdp.send('Browser.getVersion');
await cdp.detach();

await browser.startTracing(page, { path: 'trace.json', screenshots: true });
await page.goto('/heavy-dashboard');
const traceBuffer = await browser.stopTracing();
```

## Script-Disabled Contexts (`use.javaScriptEnabled`)

Disable JavaScript execution on both Chromium (`Emulation.setScriptExecutionDisabled` + OOPIF propagation) and WebKit (`WKWebpagePreferences.allowsContentJavaScript = false`) to test SSR and progressive enhancement:

```ts
// Config or test.use()
test.use({ javaScriptEnabled: false });

// Or per context
const ssrContext = await browser.newContext({ javaScriptEnabled: false });
const page = await ssrContext.newPage();
await page.goto('/pricing');
await expect(page.getByRole('heading', { name: 'Pricing' })).toBeVisible();
```
