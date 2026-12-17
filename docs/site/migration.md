---
title: Migrating from Playwright
description: Drop-in compatibility, automated codemod (playright migrate), full v0.3.17 parity matrix, and known caveats.
navOrder: 3
---

# Migrating from `@playwright/test`

PlayRight (`v0.3.17`) is designed for low-friction adoption: you can run an existing `@playwright/test` suite immediately with zero edits, or migrate permanently with one codemod command.

## Option A: Zero-Edit Drop-In Run

Run `playright test` directly inside any Playwright repository:

```bash
playright test
```

PlayRight reads your existing `playwright.config.ts` / `.js` / `.mjs` and intercepts imports of `@playwright/test` (via a Bun `--preload` `Bun.plugin` hook on Bun and a module loader hook on Node >= 22.18), routing them to PlayRight's SDK even if `node_modules/@playwright/test` is still installed.

## Option B: Automated Codemod (`playright migrate` / `playright codemod`)

When you are ready to switch imports, config files, scripts, and CI workflows permanently, preview changes first with `--dry-run`:

```bash
# Preview every file that would be updated (no files written)
playright migrate --dry-run

# Apply the full migration
playright migrate

# Or invoke via npx without a global install
npx @crewkit/playright@latest codemod . --dry-run
npx @crewkit/playright@latest codemod .
```

`playright migrate` is an alias for `playright codemod playwright-to-playright`. You can also run individual transforms (`imports`, `config`, `package-json`, `ci`):

```bash
playright codemod imports ./tests --dry-run
playright migrate --dir ./e2e --keep-playwright
```

| Flag | Purpose |
| :--- | :--- |
| `--dir <path>` | Target directory (defaults to current working directory). |
| `--dry-run` | Print a migration report of all planned edits without modifying disk. |
| `--keep-playwright` | Keep `@playwright/test` in `package.json` alongside `@crewkit/playright`. |

## Full Playwright API Parity Matrix (`v0.3.17`)

| Area | API Surface | Status | Notes |
| :--- | :--- | :--- | :--- |
| **Locators** | `locator`, `getByRole`, `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`, `getByTestId`, `selectors.setTestIdAttribute()`, `.filter()`, `.and()`, `.or()`, `.first()`, `.last()`, `.nth()`, `.count()`, `.all()`, `.boundingBox()`, `.evaluate()`, `.evaluateAll()` | **Supported** | Full `ByRoleOptions` and `has` / `hasNot` / `hasText` / `hasNotText` filters. |
| **Locator Actions** | `click`, `dblclick`, `fill`, `clear`, `press`, `pressSequentially`, `selectOption`, `check`, `uncheck`, `setChecked`, `hover`, `focus`, `blur`, `tap`, `selectText`, `highlight`, `scrollIntoViewIfNeeded`, `setInputFiles`, `dragTo`, `waitFor`, `textContent`, `innerText`, `innerHTML`, `allTextContents`, `allInnerTexts`, `inputValue`, `getAttribute`, `ariaSnapshot`, `isVisible`, `isHidden`, `isEnabled`, `isDisabled`, `isEditable`, `isChecked` | **Supported** | Includes `modifiers`, `button`, `clickCount`, `force`, `noWaitAfter`, `{ label \| value \| index }`, and in-memory `FilePayload` uploads. |
| **Handles & Selectors** | `JSHandle`, `ElementHandle`, `evaluateHandle`, `page.$` / `$$` / `$eval` / `$$eval` / `waitForSelector`, `frame.*` equivalents, `locator.elementHandle(s)` / `evaluateHandle` | **Supported** | Full remote handle lifecycle + direct & nested handle arguments across Chromium and WebKit. |
| **Locator Handlers** | `page.addLocatorHandler()`, `removeLocatorHandler()` | **Supported** | Supports `noWaitAfter`, `times`, and automatic re-triggering before actions. |
| **Page** | `goto`, `reload`, `goBack`, `goForward`, `url`, `title`, `content`, `setContent`, `evaluate`, `addInitScript`, `addScriptTag`, `addStyleTag`, `waitForURL`, `waitForLoadState`, `waitForFunction`, `waitForTimeout`, `setDefaultTimeout`, `setDefaultNavigationTimeout`, `setViewportSize`, `viewportSize`, `bringToFront`, `opener`, `workers`, `close`, `isClosed`, `fill`, `dragAndDrop`, `emulateMedia`, `screenshot`, `exposeFunction`, `exposeBinding` | **Supported** | `waitUntil`: `'load'` (default), `'domcontentloaded'`, `'commit'`, `'networkidle'`, `'smart'`. `page.pdf()` is Chromium-only. |
| **Input** | `keyboard` (`press`, `type`, `down`, `up`, `insertText`), `mouse` (`move`, `down`, `up`, `click`, `dblclick`, `wheel`) | **Supported** | Real RPC-backed input on Chromium and WebKit. |
| **Events & Dialogs** | `dialog`, `filechooser`, `popup`, `download`, `close`, `console`, `pageerror`, `worker`, `request`, `response`, `requestfinished`, `requestfailed`, `frameattached`, `framenavigated`, `framedetached` | **Supported** | `ConsoleMessage.args()` (`JSHandle[]`) and `.location()` populated on both engines. |
| **Frames** | `frameLocator()`, `locator.contentFrame()`, `page.mainFrame()`, `page.frames()`, `page.frame()`, `frame.*` | **Supported** | Same-origin and cross-origin iframes (CDP OOPIF + WebKit `WKFrameInfo`) with nested `parentFrame()` tracking. |
| **Network & HAR** | `page.route` / `context.route`, `route.{fulfill,abort,continue,fallback,fetch}`, `waitForRequest`, `waitForResponse`, `routeFromHAR`, `recordHar`, `routeWebSocket`, `request` fixture / `page.request` / `context.request` | **Supported** | Full CDP interception on Chromium; macOS 14+ WebKit uses a per-context native loopback proxy (`WKWebsiteDataStore.proxyConfigurations`). |
| **Browser & Context** | `browser.newContext` / `newPage` / `contexts` / `version` / `isConnected`, `context.storageState({ indexedDB })`, `cookies`, `addCookies`, `clearCookies`, `setOffline`, `setGeolocation`, `setExtraHTTPHeaders`, `grantPermissions`, `clearPermissions`, `newCDPSession`, `use.channel`, `use.launchOptions`, `newBrowserCDPSession`, `startTracing` / `stopTracing`, `use.javaScriptEnabled` | **Partial** | `newCDPSession`, `newBrowserCDPSession`, `startTracing`, `setGeolocation`, `userAgent`, `isMobile`, `hasTouch` are Chromium-only (WebKit rejects with `UnsupportedByEngine`). |
| **Clock** | `page.clock`, `context.clock` (`install`, `fastForward`, `pauseAt`, `resume`, `runFor`, `setFixedTime`, `setSystemTime`) | **Partial** | Applies to open top documents and documents loaded after `install()`; already-loaded iframes keep the real clock. |
| **Assertions (`expect`)** | All web-first matchers, WAI-ARIA 1.2 matchers, `toMatchAriaSnapshot`, `toMatchScreenshot`, `toHaveScreenshot`, `toBeOK`, generic Jest matchers, `expect.soft`, `expect.poll`, `expect(fn).toPass()`, `expect.extend()`, `mergeExpects()`, asymmetric matchers | **Supported** | Full YAML 1.2 `.aria.yml` snapshots and native Rust YIQ visual diffs. |
| **Test Runner & Fixtures** | `test`, `test.describe` (`skip`, `only`, `fixme`, `serial`, `parallel`, `configure`), `test.skip`, `test.only`, `test.fixme`, `test.step`, `test.use`, `test.setTimeout`, `test.slow`, `test.info`, hooks, tags, annotations, `test.extend()`, `mergeTests()` | **Partial** | Compatible tests share worker fixtures across files. See the isolation caveat below. |
| **Tracing & Video** | `use.trace`, `context.tracing`, `playright show-trace`, `use.video`, `recordVideo`, `page.video()` | **Supported** | Playwright Trace Viewer v7 `.zip` archives and `.webm` videos across Chromium and WebKit. |
| **Reporters** | `terminal`, `list`, `agent`, `json`, `junit`, `github`, `blob`, `html`, `null`, `merge-reports`, `show-report` | **Supported** | The `line` reporter prints numbered results at completion. The `dot` reporter maps to `terminal`. |
| **Tooling & Debugging** | `playright test --ui`, `playright test --debug`, `playright codegen`, `page.pause()` | **Partial** | Component testing (`experimental-ct`, issue #75) is on the backlog. |
| **Engines & Platforms** | Chromium (macOS & Linux), WebKit (macOS `WKWebView`), Firefox, Windows | **Partial** | WebKit is macOS-only; Firefox (#86) and Windows (#85) are on the backlog. |

## Known Caveats & Behavioral Differences

Keep these specific differences in mind when migrating a Playwright suite:

1. **Async promise matchers (`expect(promise).rejects` / `.resolves`)**: Prefer `try { await fn(); } catch (err) { expect(err).toMatch(...); }` or `expect(() => ...).toThrow()` where your suite uses Jest's `.rejects` / `.resolves` chains.
2. **Conditional `test.skip(condition, reason)` inside a test body**: Calling `test.skip(true, 'reason')` inside a test body skips the test dynamically; note that `test.slow()` at file or `describe` level applies only to tests declared **after** the call in that scope.
3. **Worker-scoped fixtures** use separate fixture pools when worker registrations or worker option values differ. Pools in one process share JavaScript globals. Store mutable state in fixtures.
4. **First-run screenshot baselines**: Just like Playwright, a missing `toMatchScreenshot()` / `toHaveScreenshot()` baseline writes the file and **fails** the test on the first run; pass `-u` / `--update-snapshots` to accept new baselines.
5. **Download filenames**: `download.suggestedFilename()` is sanitized for safe path joining (strips directory traversal, control characters, and leading dots: `../../.zshrc` becomes `_zshrc`), whereas Playwright returns the raw header value.
6. **WebKit is macOS-only**: WebKit uses Apple's native `WebKit.framework` via the 336 KB Swift 6 helper. On Linux, `--engine webkit` and WebKit projects are unavailable.
7. **Backlog items**: Firefox engine support ([#86](https://github.com/karibew/Playright/issues/86) — `Desktop Firefox` preset currently runs on Chromium), Windows support ([#85](https://github.com/karibew/Playright/issues/85)), and Component Testing (`experimental-ct`, [#75](https://github.com/karibew/Playright/issues/75)) are tracked on the roadmap.
