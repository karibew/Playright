# Upstream Playwright Page Conformance Suite

Real-browser behavioral conformance harness covering core `microsoft/playwright`
v1.56.1 `tests/page/` categories using only public `@playwright/test` APIs (zero
mocked internals, zero PlayRight-only APIs).

## Categories (`specs/`)

- `navigation.spec.ts` — `goto`, redirect chains, `referer`, `goBack`/`goForward` (`Response | null`), hash/pushState history, `reload`, `waitForURL`
- `network.spec.ts` — `route.fulfill`/`continue`/`abort`, cookie preservation & header deletion, `setExtraHTTPHeaders`, cookies, `304` revalidation, `setHTTPCredentials` (`401` + revocation), `BrowserContext.prependListener`, request/response identity
- `locators.spec.ts` — semantic locators & filters, `Locator.describe`, `Locator.frameLocator`, `fill`/`selectOption({ force })`, `click({ delay })`, `dragTo({ sourcePosition, targetPosition, trial })`, `Page.setChecked`/`dispatchEvent`/`type`/`tap`
- `evaluate.spec.ts` — `evaluate` codec & Promises, `evaluateHandle`, `exposeFunction`, `addInitScript`, `waitForFunction`
- `frames-dialogs.spec.ts` — nested `frames()`/`frameLocator`, `alert`/`confirm`/`prompt` dialogs, popups, downloads, file uploads, `console`/`pageerror`
- `screenshots-expect.spec.ts` — `page.screenshot({ clip, omitBackground, style })`, `expect(page).toHaveScreenshot({ clip, stylePath, omitBackground, timeout })`, web-first `expect` assertions

## Run locally

Build `playright-cli` first and ensure `chrome-headless-shell` is on `PATH` (or
set `PLAYRIGHT_CHROME_PATH`). From the repository root run:

```sh
nice -n 19 cargo build -j 2 -p playright-cli
nice -n 19 node bench/upstream/page/run-page.mjs
```

Optional arguments:

```sh
nice -n 19 node bench/upstream/page/run-page.mjs navigation.spec.ts
nice -n 19 node bench/upstream/page/run-page.mjs --workers=1 --browser=webkit
```

> **macOS / WebKit notes:** `playwright.config.ts` sets `deviceScaleFactor: 1` (and
> `screenshots-expect.spec.ts` passes `scale: 'css'`) so exact pixel-dimension assertions pass on
> 2x Retina macOS displays. `run-page.mjs` binds `http://127.0.0.1:<port>` by default; on macOS
> WKWebView, bare loopback addresses bypass the local HTTP proxy, so `network.spec.ts`
> `page.route()` interception cases require a non-loopback hostname (such as
> `playright-test.localhost` mapped to `127.0.0.1` in `/etc/hosts`) rather than `127.0.0.1`.

## Baseline contract

`baseline-page.json` pins the reference Playwright version (`1.56.1`) and maps
known allowed failures (`"failures": {}` — **0 allowed failures**).

`run-page.mjs` starts a self-contained local HTTP server (`server.mjs`) on an
ephemeral loopback port, runs `playright test --workers=2 --reporter=json` in an
isolated `PLAYRIGHT_RUNTIME_DIR`, verifies every test result against
`baseline-page.json`, writes `test-results/page-conformance.json`, and exits
non-zero on any failure, timeout, top-level runner error, or skipped test.
