# Acme Tasks: end-to-end suite

A small multi-page web app ("Acme Tasks") and the Playwright suite its team runs against it.
The app is vanilla HTML/JS/CSS served by a plain `node:http` server; there are no runtime
dependencies and no external network access (no CDN, fonts or analytics).

## Running

### With PlayRight (acceptance suite)

From the PlayRight repository root (builds the release binary + SDK and runs the full suite):

```bash
make test-realistic
```

Or run directly inside `trials/realistic-suite/` with an installed `playright` binary (locally or as a pre-release check):

```bash
playright test                    # runs setup + chromium + webkit projects
playright test --project=chromium
playright test --project=webkit
```

### With upstream Playwright (baseline comparison)

```bash
npm install                       # installs @playwright/test 1.65.2 (the only dependency)
npx playwright install chromium webkit
npx playwright test               # starts the app on http://127.0.0.1:4173 via webServer
npx playwright test --project=chromium
npx playwright show-report        # HTML report (never opened automatically)
npm start                         # run the app alone (PORT=4173 by default)
```

Visual baselines live in `tests/visual.spec.ts-snapshots/` (one per browser, darwin).
On another OS, regenerate them with `npx playwright test visual.spec.ts --update-snapshots`.

Demo accounts (fixture data, not secrets): `alice@acme.test` / `correct-horse`,
`bob@acme.test` / `battery-staple`.

## How the suite is organised

- **Projects**: `setup` (`tests/auth.setup.ts`) signs in through the login form and saves
  `playwright/.auth/user.json`; `chromium` and `webkit` depend on it and reuse that storage state.
  Logged-out scenarios (`tests/login.spec.ts`) override it with `test.use({ storageState: { cookies: [], origins: [] } })`.
- **Test isolation**: the server keeps one in-memory copy of the seed per *namespace*, chosen by the
  `x-acme-namespace` request header. A worker-scoped `namespace` fixture (`<project>-w<workerIndex>`)
  is injected into `extraHTTPHeaders`, so every page, frame and API request of a worker hits its own data.
  An auto fixture calls `POST /api/reset` before each test. Tests in one worker run one at a time, so
  `fullyParallel` is safe.
- **Fixtures** (`tests/fixtures/test.ts`): `namespace` and `seed` (worker-scoped), `api`
  (`AcmeApi` over the `request` fixture), `resetData` (auto), `dashboardPage` and `projectPage`
  (page objects in `tests/pages/`).

## Feature coverage

| Feature | Spec file |
|---|---|
| UI login, storage state for the other projects | `tests/auth.setup.ts` |
| Login redirect, validation, wrong password alert, remember-me cookie, `next` redirect, sign out | `tests/login.spec.ts` |
| Dashboard stats, project table (sorting, debounced search, filters), tabs, row context menu, clipboard, console | `tests/dashboard.spec.ts` |
| Date widget and sprint countdown under a fixed clock and different time zones | `tests/today-widget.spec.ts` |
| Project edit form (select, radios, date, multi-select, textarea), toast, validation, tasks, inline rename | `tests/project-details.spec.ts` |
| Settings switches, localStorage, theme vs emulated color scheme, modal `<dialog>`, `window.confirm` | `tests/settings.spec.ts` |
| Route mocking, aborting, header rewriting, response patching, context-wide routes | `tests/network.spec.ts` |
| Same-origin iframe and nested iframe (report builder, chart) | `tests/reports-frames.spec.ts` |
| File upload (paths, buffers, clearing), multi-select with modifier click, CSV download | `tests/files.spec.ts` |
| Help popup, hover submenu, account menu (keyboard and mouse), skip link, footer, mobile layout in French | `tests/navigation.spec.ts` |
| Second user in another context, injected and cleared cookies, per-context localStorage | `tests/collaboration.spec.ts` |
| REST API: list, filter, validation, 404, auth, cookies, serial create/update/delete lifecycle | `tests/api.spec.ts` |
| Visual regression of the brand logo | `tests/visual.spec.ts` |

## Playwright APIs exercised

**Config**: `defineConfig`, `devices`, `testDir`, `fullyParallel`, `forbidOnly`, `retries`, `workers`,
`reporter` (`list` + `html` with `open: 'never'`), `use.baseURL`, `trace: 'on-first-retry'`,
`screenshot: 'only-on-failure'`, `testIdAttribute`, `locale`, `timezoneId`, `colorScheme`,
`projects` with `dependencies` and `storageState`, `testMatch`, `webServer` (`url`, `env`,
`reuseExistingServer: !process.env.CI`).

**Structure**: `test.extend` (test and worker fixtures, `auto` fixture, overriding the built-in
`extraHTTPHeaders` option), `test.describe` (nested), `test.describe.configure({ mode: 'serial' })`,
`beforeEach` / `afterEach` / `beforeAll` / `afterAll`, `test.step`, `test.skip(condition, reason)`,
`test.fixme`, `test.slow`, `test.use` (`storageState`, `viewport`, `locale`, `timezoneId`, `colorScheme`),
tags and annotations, parametrised tests in loops, `testInfo.outputPath`, `testInfo.attach`,
`testInfo.status` / `expectedStatus`, `workerInfo.workerIndex` / `project.name`.

**Locators**: `getByRole` (`name`, `exact`, `level`, `checked`, `expanded`, `pressed`, `selected`),
`getByLabel`, `getByPlaceholder`, `getByText`, `getByTestId`, `getByTitle`, `getByAltText`,
`locator` chaining, `filter({ hasText, has, hasNot, hasNotText })`, `nth` / `first` / `last`,
`and` / `or`, `frameLocator` (nested), `contentFrame`, `locator.all()`, `innerText`, `textContent`,
`boundingBox`.

**Actions**: `click` (`button: 'right'`, `modifiers: ['ControlOrMeta']`), `dblclick`, `fill`, `clear`,
`press`, `pressSequentially`, `check` / `uncheck` / `setChecked`, `selectOption` (value, label, multiple),
`setInputFiles` (paths, buffer, empty list), `hover`, `focus`, `scrollIntoViewIfNeeded`,
`page.keyboard.press`, `page.mouse.move` / `down` / `up`, `page.goto` / `reload`, `page.evaluate`.

**Assertions**: `toBeVisible`, `toBeHidden`, `toBeEnabled`, `toBeDisabled`, `toBeChecked`
(incl. `{ checked }`), `toBeEditable`, `toBeFocused`, `toBeEmpty`, `toBeAttached`, `toBeInViewport`,
`toHaveText` / `toContainText` (strings, regexes, arrays), `toHaveValue`, `toHaveValues`,
`toHaveAttribute`, `toHaveClass`, `toHaveCount`, `toHaveURL`, `toHaveTitle`, `toHaveCSS`, `toHaveId`,
`toHaveAccessibleName`, `toHaveAccessibleDescription`, `toMatchAriaSnapshot`, `toHaveScreenshot`,
`toBeOK`, `expect.poll`, `expect.soft`, `expect(...).toPass`, custom messages, and generic matchers
(`toBe`, `toEqual`, `toMatchObject`, `toContain`, `toContainEqual`, `toHaveLength`, `toMatch`,
`toBeGreaterThan`, `toBeTruthy`, `toBeNull`, `expect.any`, `expect.objectContaining`).

**Network**: `page.route` with `fulfill({ json })`, `fulfill({ response, json })`, `fulfill({ body, contentType })`,
`abort('internetdisconnected')`, `continue({ headers })`, `route.fetch()`, `page.unroute`,
`context.route`, `page.waitForRequest`, `page.waitForResponse`, `request.postDataJSON`,
`request.headerValue`, `request.response()`, `response.headers()` / `headerValue` / `headersArray()`.

**API testing**: `request` fixture (`get` with `params` / `headers`, `post` with `data` / `multipart`,
`put`, `delete`), `playwright.request.newContext` (`baseURL`, `storageState`, `extraHTTPHeaders`),
`apiRequestContext.storageState()`, `dispose()`, `page.request` sharing the browser cookie jar.

**Auth and storage**: setup project + `context.storageState({ path })`, `browser.newContext()`,
`context.addCookies`, `context.clearCookies({ name })`, `context.cookies`, `context.grantPermissions`,
`localStorage` via `page.evaluate`.

**Events and emulation**: `page.on('dialog')` / `page.once` with `accept` / `dismiss`,
`page.waitForEvent('popup')`, `context.waitForEvent('page')`, `page.waitForEvent('download')` with
`suggestedFilename` and `saveAs`, `page.on('console')`, `page.on('request')`, `page.emulateMedia`,
`page.clock.setFixedTime`, `page.clock.install`, `page.frames()`, `page.frame({ url | name })`,
`frame.parentFrame()`, `page.mainFrame()`.

## Deliberately not covered

- **Drag and drop**: the task list has no drag handles yet; `tests/project-details.spec.ts` keeps a
  `test.fixme` that documents the intended `dragTo` behaviour.
- **HAR recording / replay**: left out to keep the suite self-contained.
- **Skip link in WebKit** and **clipboard in WebKit** are skipped with `test.skip(browserName === ...)`:
  WebKit does not tab to links by default and cannot be granted clipboard permissions.
