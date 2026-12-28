<p align="center">
  <img src="./docs/assets/hero-banner.svg" alt="PlayRight — Because we do things Right. Agent-native browser runtime and zero-cold-start E2E test engine." width="100%" />
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Single_Rust_Binary-19.3_MB_(macOS)-10B981?style=flat-square&labelColor=060911" alt="Single 19.3 MB Rust binary on macOS" />
  <img src="https://img.shields.io/badge/Swift_6_WKWebView-456_KB-8B5CF6?style=flat-square&labelColor=060911" alt="456 KB Swift 6 WKWebView Helper" />
  <img src="https://img.shields.io/badge/15_Parallel_Sessions-188.5_MB_RAM-059669?style=flat-square&labelColor=060911" alt="15 Parallel Sessions at 188.5 MB RSS" />
  <img src="https://img.shields.io/badge/Drop--in-%40crewkit%2Fplayright-3B82F6?style=flat-square&labelColor=060911" alt="Drop-in @crewkit/playright" />
  <img src="https://img.shields.io/badge/Built--in_MCP-26_Tools-F59E0B?style=flat-square&labelColor=060911" alt="26 Built-in MCP Tools" />
  <img src="https://img.shields.io/badge/Platform-macOS_%2B_Linux-334155?style=flat-square&labelColor=060911" alt="macOS and Linux" />
</p>

<p align="center">
  <a href="#thirty-seconds">30-Second Tour</a> &nbsp;·&nbsp;
  <a href="#benchmarks">Measured Benchmarks</a> &nbsp;·&nbsp;
  <a href="#vision-capsules">Vision &amp; Batching</a> &nbsp;·&nbsp;
  <a href="#e2e-runner">@crewkit/playright</a> &nbsp;·&nbsp;
  <a href="#dual-engine">Dual-Engine WebKit</a> &nbsp;·&nbsp;
  <a href="#architecture">Architecture</a> &nbsp;·&nbsp;
  <a href="#quickstart">Quickstart &amp; CLI</a> &nbsp;·&nbsp;
  <a href="#mcp-skill">MCP (26 Tools)</a>
</p>

---

**PlayRight** replaces *N* redundant Node.js drivers and ~7.8 GB of idle browser trees with **one `19.3 MB` single-binary Rust control plane (`playrightd`)**, vision-first Set-of-Mark Context Capsules (~300 tokens), a drop-in **`@crewkit/playright`** runner that keeps browsers warm between runs, and a **`456 KB`** zero-download macOS `WKWebView` backend.

<br />

<table>
  <tr>
    <td width="33%" valign="top">
      <h3>AI Coding Agents</h3>
      <strong>41× less RAM · 1-turn actions</strong>
      <br /><br />
      Run 15 worktrees or subagents in <strong>188.5 MB RSS</strong> total. Collapse multi-step logins into a single <code>playright do</code> command, pierce Shadow DOM &amp; iframes with <code>@1..@N</code> refs, and get HTTP <code>4xx/5xx</code> response bodies + console errors automatically on every turn.
    </td>
    <td width="33%" valign="top">
      <h3>TypeScript E2E Suites</h3>
      <strong>20 parallel tests in 0.72s</strong>
      <br /><br />
      Swap one import line from <code>@playwright/test</code> to <code>@crewkit/playright</code> (or run <code>npx @crewkit/playright@latest codemod .</code>). Tests lease standby contexts over a <code>0600</code> Unix socket, run in-page <code>MutationObserver</code> assertions, compute native Rust YIQ visual diffs, and emit copy-paste-free <strong>Agent Failure Capsules</strong>.
    </td>
    <td width="33%" valign="top">
      <h3>Chrome + Safari Parity</h3>
      <strong>456 KB · 0 MB downloads</strong>
      <br /><br />
      Pair shared Chromium (<code>--remote-debugging-pipe</code>) with native macOS <code>WKWebView</code>. Capture <code>2560×1600</code> Retina WebP frames over POSIX shared memory in <strong>12 ms</strong> and catch WebKit layout shifts with <code>playright diff-engines</code>.
    </td>
  </tr>
</table>

<a id="thirty-seconds"></a>

## PlayRight in 30 Seconds

**1. Agent-native browser loop in 1 turn (`--as` Auth Vault + `do` batching):**

```bash
# Authenticate once and save cookies + localStorage/sessionStorage (0600 vault)
playright open http://localhost:3000/login
playright do 'fill @1 "admin@acme.dev"' 'fill @2 "secret"' 'click @3' 'wait --url "**/dashboard"' --snap
playright auth save admin

# Reuse across any parallel subagent or test context in < 5 ms — zero re-login
playright open http://localhost:3000/billing --as admin --session feat-billing
```

**2. Drop-in E2E replacement — swap one import, keep your workflow:**

```diff
- import { test, expect } from '@playwright/test';
+ import { test, expect } from '@crewkit/playright';

  test.use({ as: 'customer' });

  test('applies coupon and checks visual layout', async ({ page }) => {
    await page.route('/api/*', (route) => route.fulfill({ json: { total: '$39.00' } }));
    await page.goto('/checkout');
    await page.getByLabel('Promo code').fill('SAVE20');
    await page.getByRole('button', { name: 'Apply' }).click();
    await expect(page.getByTestId('order-total')).toHaveText('Total: $39.00');
    await expect(page.getByTestId('summary-card')).toMatchScreenshot('checkout-card');
  });
```

```bash
# Run on Bun or Node >= 22.18 native TypeScript against warm daemon contexts (no cold browser launch)
playright test tests/ --workers=4
```

**3. Catch Safari/WebKit regressions before production — without a 400 MB browser download:**

```bash
# Launch Chromium and native macOS WKWebView side by side on the exact URL & auth profile
playright open http://localhost:3000/pricing --as pro --engine both

# Run Rust YIQ pixel diff + semantic bounding-box shift analysis (returns exact element dx/dy)
playright diff-engines --threshold 0.15
```

---

<a id="why-playright"></a>

## Why PlayRight Exists: Killing the 3 Taxes of Browser Automation

Playwright was built for single, human-authored test runs. As soon as 10–20 parallel coding agents, git worktrees, and tight TDD feedback loops hit one laptop, three architectural taxes stack up:

1. **The Memory Tax (`~7.8 GB` vs `188.5 MB`)** — Standard Playwright & Playwright MCP spawn an independent Node.js server *and* a full Chromium process tree (`Browser` + `GPU` + `Network` + `Utility` + `Renderer`) per agent. Fifteen agents pin ~6–10 GB of RAM while sitting idle 90% of the time waiting on LLM inference.
2. **The Token & Round-Trip Tax (`40k+` tokens vs `~300` tokens)** — Raw DOM/ARIA snapshots burn tens of thousands of context tokens every step, raw screenshots leave models guessing pixel coordinates, and filling a 4-field form costs 5 slow LLM round-trips instead of 1 batched IPC call.
3. **The HMR & Cold-Start Tax (`~3.8s` boot vs `0.72s` whole 20-test suite)** — Naive `networkidle` waits hang forever on Next.js (`/_next/webpack-hmr`), Vite (`/@vite/client`), SSE streams, and analytics beacons—forcing brittle `sleep` hacks—while `npx playwright test` boots transpilers, Node workers, and fresh browsers before line 1 executes (~3.8 s on our macOS reference machine; an independent Linux run measured ~0.6 s — see [Platform Support & Known Limits](#platform-limits)).

PlayRight terminates all three taxes in a single binary: `playright` (CLI + `playrightd` daemon + MCP stdio server).

<a id="benchmarks"></a>

## Measured Benchmarks & Comparison

<p align="center">
  <img src="./docs/assets/ram-benchmark.svg" alt="Measured Apple Silicon benchmark: PlayRight uses 188.5 MB total RSS for 15 concurrent sessions vs ~7,800 MB with Playwright, 206.6 MB for 4 live WKWebView contexts, and finishes 20 parallel E2E tests in 721 ms at 64.6 MB RAM." width="100%" />
</p>

> All PlayRight numbers below are directly measured on Apple Silicon via our end-to-end integration suites ([`phase1_acceptance.rs`](crates/playright-cli/tests/phase1_acceptance.rs), [`phase2_acceptance.rs`](crates/playright-cli/tests/phase2_acceptance.rs), [`phase3_acceptance.rs`](crates/playright-cli/tests/phase3_acceptance.rs), and [`hardening_acceptance.rs`](crates/playright-cli/tests/hardening_acceptance.rs)), in release builds (`cargo test --release`, median of 3 runs). Headless Chromium runs without the GPU by default (software rendering, which drops its ~250 MB GPU process; `PLAYRIGHT_CHROME_GPU=1` or `[engines.chromium] gpu = true` brings it back, and a headed browser always keeps it). Dual-engine RAM is read once stable after the suite.

| Capability | Playwright + Node MCP | PlayRight (Measured) |
| :--- | :--- | :--- |
| **Shipped Binary Footprint** | ~1.2 GB downloaded browser binaries + Node | **`19.3 MB`** Rust CLI/daemon + **`456 KB`** Swift 6 WebKit helper on macOS (+ the pinned `chrome-headless-shell`, ~110 MB compressed, downloaded once on first use; Linux: ~19 MB glibc binary + the same one-time download, ~282 MB unpacked) |
| **Process Model** | *N* Node servers + *N* full browser trees | **1** Rust daemon (`playrightd`) + shared multi-context Chromium & WebKit pools |
| **15 Concurrent Sessions RAM** | ~7,800 MB (`~6–10 GB`) | **`188.5 MB`** total RSS (`4` Hot/Frozen + `11` Cold hibernated sessions — **41× lighter · ~97.6% less RAM**) |
| **WebKit-Only Tree RAM** | ~350–450 MB custom WebKit build | **`206.6 MB`** across **4 live `WKWebView` contexts** (`Chromium` lazy=off) |
| **20-Test E2E Suite Runtime** | ~3,800 ms cold boot *before* test 1 starts (macOS reference machine; ~600 ms measured independently on Linux) | **`721 ms` (`0.72 s`) total wall time** (`--workers=4`, **`64.6 MB`** total RAM) |
| **20-Test Dual-Engine Matrix** | Separate WebKit + Chrome spawns | **`20/20` passing** across Chromium + WebKit at **`422.2 MB`** combined RSS |
| **Retina Visual Capture** | Base64 PNG round-trip through Node | **`12 ms` median** for `2560×1600` `takeSnapshot` -> POSIX `shm_open` -> SoM + WebP |
| **Warm Page Open + Settle** | ~2,000–5,000 ms cold boot | **`79 ms` end-to-end** (incl. CLI spawn) · **`< 20 ms`** standby context claim |
| **Agent Vision & Context** | 20k–40k token DOM tree or unindexed PNG | **Context Capsule (~300–800 tokens)**: `@1..@N` SoM WebP + typed telemetry deltas |
| **Multi-Step Forms** | 1 LLM turn per click/fill | **1-Turn Batching**: `playright do '...' --snap` (`244 ms` for 3-step batch + SoM + delta) |
| **Dev Server / HMR** | `networkidle` stalls on HMR WebSockets | **HMR-Aware Smart Settle**: ignores HMR/SSE/telemetry + 50 ms DOM quiet window |
| **Cached Cold Read** | Requires live browser process | **`< 2 ms`** via `playright snap --cached` without waking a `COLD` tab |

---

<a id="vision-capsules"></a>

## Vision-First Context Capsules, 1-Turn Batching & Smart Settle

<p align="center">
  <img src="./docs/assets/som-capsule.svg" alt="PlayRight Set-of-Mark checkout mockup annotated with @1..@6 role-colored badges on the left, paired with a ~300-token Context Capsule and HTTP 422 telemetry delta on the right." width="100%" />
</p>

### Single-Pass Set-of-Mark (`crates/playright-vision`)
- **Zero Blind Coordinates**: Captures interactive controls in one pass—piercing **open `shadowRoot` trees** and **same-origin iframes**—and paints crisp role-colored `@1..@N` pills in pure Rust using greedy overlap avoidance (`#2563EB` buttons, `#059669` inputs, `#D97706` links, `#7C3AED` selects/checkboxes).
- **Privacy by Default**: Sensitive `input[type="password"]` values are automatically masked (`••••`) before reaching terminal text output.
- **Automatic Telemetry Delta Ring**: Every action drains *only new* `console.error` / `console.warn` entries, uncaught exceptions, HTTP `>= 400` responses (**with the first 512 bytes of JSON/text error body**), and active Next.js/Vite build error overlays emitted since the previous step.
- **4-Tier React Re-Render `@ref` Resilience**: If a client framework remounts nodes between commands, `playright click @3` resolves cleanly across:
  1. Exact CDP `backendNodeId` (`isConnected` verified)
  2. Unique `(role, accessible_name)` semantic match
  3. Compact `fallback_css` selector
  4. Spatial motion tracking (`< 120px` drift) — or a structured `StaleRef` error with the top 3 `near_matches`.

### 1-Turn Action Batching & HMR-Aware Smart Settle
Instead of paying 5 consecutive LLM inference turns for a single form:

```bash
playright do \
  'open http://localhost:3000/login' \
  'fill @1 "dev@playright.dev"' \
  'fill @2 "supersecret"' \
  'click @3' \
  'wait --url "**/dashboard"' \
  --snap
```

Mid-batch navigations refresh `RefMap` automatically between steps. If step `i` fails, `playrightd` halts immediately and returns `failed_step_index`, `near_matches`, `telemetry_delta`, and an annotated failure `.webp`.

Before any click or fill fires, PlayRight enforces **Pre-Action Actionability** inside the page: scrolling into view, verifying element detachment/visibility, 2-frame `requestAnimationFrame` layout stability (`< 0.5px`), auto-waiting for `disabled -> enabled` transitions, and executing a **5-point hit-test** through Shadow DOM boundaries—reporting the exact obstructing node (e.g., `"target '#checkout' is obscured by div[role=dialog] 'Cookie Consent'"`) instead of timing out silently. After the action completes, **HMR-Aware Smart Settle** ignores `WebSocket`, `EventSource`, Next.js/Vite HMR channels (`/_next/webpack-hmr*`, `/@vite/client*`, `/__vite_ping*`, `sockjs-node`), and analytics endpoints (`PostHog`, `Sentry`, `Google Analytics`), settling dev apps cleanly in **~50 ms**.

---

<a id="e2e-runner"></a>

## Zero-Cold-Start `@crewkit/playright`, Agent Failure Capsules & `export-test`

`@crewkit/playright` ([`packages/test`](packages/test)) ships a full drop-in TypeScript testing framework backed by `playrightd` over Unix domain sockets—with **Bun** primary execution and zero-config **Node.js (>=22.18.0)** native TypeScript fallback:

- **In-Daemon Locator AST & `MutationObserver` Assertions**: Chained locators (`getByRole`, `getByLabel`, `getByText`, `getByTestId`, `.filter({ has, hasNot, hasText })`, `.and()`, `.or()`, `.nth()`), nested `frameLocator()` / `.contentFrame()`, and `locator.dragTo()` / `page.dragAndDrop()` evaluate inside Chromium CDP and native macOS `WKWebView` without Node polling storms.
- **Complete Modern Playwright API**: `expect.soft` multi-error accumulation, `expect.poll`, `expect.extend()` / `mergeExpects()` / `mergeTests()`, `toHaveText([...])` / `toContainText([...])` multi-element array matchers, `locator.waitFor()` / `isHidden()` / `isDisabled()` / `isEditable()`, `selectOption({ label | value | index })`, `selectors.setTestIdAttribute()`, `JSHandle` / `ElementHandle`, `page.pdf()`, interactive `page.on('dialog')` / `waitForEvent('dialog')`, multi-tab `context.newPage()` / `waitForEvent('popup')` / `context.waitForEvent('page')`, context cookie & `storageState()` management (`cookies`, `addCookies`, `clearCookies`, `storageState`), real RPC-backed `keyboard` / `mouse` / `setViewportSize`, `page.route()` / `context.route()` / `routeWebSocket()` / `routeFromHAR()` + `recordHar`, `use.video` & `use.trace` (Trace Viewer v7 + `playright show-trace`), `page.pause()` / `--debug` / `--ui` / `codegen`, `describe.{skip,only,fixme}`, `test.setTimeout()`, `--shard <x/y>`, post-`use()` fixture teardown guaranteed even when assertions fail, process-group (`-pgid`) `webServer` supervision, and 9 reporters (`terminal`, `list`, `agent`, `json`, `junit`, `github`, `blob`, `html`, `null`) with `playright show-report` and `playright merge-reports`.

### Live resource usage

Run `playright top` in a terminal to refresh every two seconds. Press Ctrl+C to leave. The command observes an existing daemon in the current runtime directory. It does not start one. After upgrading, restart an older daemon to enable monitoring.

```sh
playright top --once          # one human-readable report
playright top --json          # one snapshot for an agent
playright top --json --watch  # one JSON object per line
```

The busiest processes appear first. Look up a runner PID to see the CPU and RSS of its process tree, including workers, setup processes and its detached reaper. Only PIDs registered by the runner appear as `worker`. Setup and other descendants appear as `runner-helper`. The daemon's own reaper contributes to machine totals only. Waiting runs show requested slots and running projects show granted slots. Web servers show their port, lease count and idle time. Browser and web server costs appear separately because runs can share them.

Session rows show the engine, lifecycle state, seconds in that state and idle time. For test sessions, `session_workers` links the session ID to its owning worker's sample where available. A worker can own several sessions. A dash or JSON `null` means no worker could be attributed. Browsers can share renderers between pages, so the report does not assign browser CPU or RSS to individual tabs.

CPU is the OS `ps` estimate (lifetime average on Linux). RSS is summed across distinct PIDs and can include shared memory more than once. Detached WebKit services outside the helper tree are excluded. Snapshots omit page titles, URLs, environment values and command lines.

### Shared worker budget

All test runs using one daemon share a worker limit. The default is the smaller of half the available CPU threads and one worker per 4 GiB of physical memory, rounded down and limited to 1–8. To override it, set `max_workers = 2` under `[daemon]` in `~/.playright/config.toml`, or set `PLAYRIGHT_MAX_WORKERS=2` when starting the daemon. The environment wins. Restart the daemon after changes.

`--workers` still limits each run. A project asks for at most the number of jobs it can run and the daemon limit. If those slots are busy, the runner reports the wait on stderr. Projects queue in arrival order. Exiting or killing a runner frees its slots. Separate runtime directories use separate daemons and budgets. Browser hot tabs and web servers retain their own limits.

### JavaScript worker runtime (`PLAYRIGHT_JS_RUNTIME`)

Test workers automatically prefer **Bun** when available on `PATH` and fall back to **Node.js** (`>= 22.18.0`). Set `PLAYRIGHT_JS_RUNTIME=node` (or `PLAYRIGHT_JS_RUNTIME=bun`, or an explicit binary path) to force a specific runtime. When Bun is selected, `--conditions=...` flags from `NODE_OPTIONS` (such as `NODE_OPTIONS=--conditions=react-server`) are forwarded automatically; when Node.js is selected, native type-stripping is used on the fast path, constructor parameter properties are desugared automatically when needed, and full TypeScript emit syntax (`enum`, `namespace`, `.tsx`) delegates to the project's `typescript` package when installed.

### Sharing a local web server

Use port `0` on a loopback URL for a command that listens on `PORT`. The daemon picks a port per worktree. Runs in the same directory can share the process when the command, effective environment and origin match.

```ts
export default defineConfig({
  webServer: {
    command: 'next dev --hostname 127.0.0.1',
    url: 'http://127.0.0.1:0/health',
    env: { APP_MODE: 'test' },
  },
});
```

With one dynamic server, hooks and workers get `PORT` and the server origin as the default `baseURL`. A matching `use.baseURL` such as `http://127.0.0.1:0/app/` keeps its path. Other explicit URLs stay unchanged. With multiple servers, global setup can read each resolved `config.webServer[i].url` and export the addresses tests need. For an already built Next.js app, use `next start --hostname 127.0.0.1` when hot reload is unnecessary. PlayRight never runs a build automatically.

The server runs in the directory of the config file, as in Playwright, and with the umask the daemon was started with. It inherits the runner environment except for eleven per-agent or per-terminal variables: `AGENT_INDEX`, `PLAYRIGHT_SESSION`, `AGENT_SESSION_ID`, `CLAUDE_SESSION_ID`, `CODEX_THREAD_ID`, `TERM_SESSION_ID`, `ITERM_SESSION_ID`, `TMUX_PANE`, `SHLVL`, `OLDPWD` and `_`. They would split sharing between agents in one worktree. Set one explicitly in `webServer.env` if it changes application behavior. Readiness accepts HTTP 200–403 and retries transient failures such as 503. HTTPS probes require `/usr/bin/curl` and a trusted certificate.

A fixed URL keeps its port. By default a user-started server there stays running and outside the daemon budget. Set `reuseExistingServer: false` to reject an external listener. A daemon-managed fixed port is released when the last run finishes. Different worktrees cannot borrow each other's managed ports.

These defaults in `~/.playright/config.toml` allow two managed servers at once and keep dynamically allocated servers warm for 30 seconds after the last run. Set the delay to zero for immediate teardown. A new request evicts the oldest idle server if needed. When all slots are actively leased, the run waits in arrival order, says so on stderr, and starts once a slot frees. A run that needs several servers first waits on a lock that is polled, so it is not in that order. Killing a waiting run, or reaching `--global-timeout`, removes it from the queue. Time spent waiting does not count against the server's `timeout`.

```toml
[daemon]
max_web_servers = 2
web_server_idle_secs = 30
```

### Agent Failure Capsules (`--reporter=agent`)
Under AI agent environments, failures automatically emit everything needed to diagnose and patch the bug in **one turn**:

```text
FAIL  tests/checkout.spec.ts:24:5 › applies promo code and charges card [chromium] (612ms)
  Error: expect(locator).toHaveText("Total: $39.00") failed (timeout 5000ms)
    Locator: getByTestId("order-total")
    Expected: "Total: $39.00"
    Received: "Total: $49.00"

  Near Matches on Page:
    1. [testid="cart-total"] "Subtotal: $49.00"
    2. [role="status"] "Promo code SAVE20 failed to apply"

  Visual Evidence:
    Failure Snapshot (SoM): test-results/checkout-applies-promo-code-chromium/failure-som.webp

  Telemetry Window (last 5 events before failure):
    [network] HTTP 422 POST http://localhost:3000/api/promo -> {"error":"COUPON_EXPIRED"}
    [console.error] CouponService.ts:31 Uncaught CouponError: COUPON_EXPIRED
```

### Interactive Session → Permanent Test (`export-test` & `record`)

```bash
# Convert any exploratory CLI session directly into a clean TypeScript spec
# (deduplicates fills, drops misclicks, lifts test.use({ as }), inserts assertions)
playright export-test tests/checkout.spec.ts --name "completes checkout"

# Or record interactively in a real headful window
playright record http://localhost:3000 -o tests/smoke.spec.ts

# Values typed into fields recognised as password / one-time-code / credit-card fields are not
# recorded (detection is by field type, autocomplete and name: review a spec before sharing it).
# The spec reads them from the environment and refuses to run when they are unset; credentials
# in a visited URL (user info, ?token=…, ?code=…, a token in the path or the hash route) become
# PLAYRIGHT_URL_<NAME> the same way (a second value under the same name gets _2, _3…). Text passed
# to `wait --text` and values you assert on are exported as written. A recorded action whose
# locator is not one PlayRight generates is left out of the spec, with a comment saying so.
#   await page.getByLabel("Password").fill(secret("PLAYRIGHT_SECRET"));
PLAYRIGHT_SECRET='…' playright test tests/checkout.spec.ts

# Run visual regressions (negative .not.toMatchScreenshot never corrupts baselines under -u)
playright test tests/checkout.spec.ts -u
playright test tests/checkout.spec.ts --workers=4
playright test --shard 1/4 --reporter=list

# Inspect, accept, reject, or undo visual diffs in the local Visual Review UI
# (4 modes: Side-by-Side, Swipe, Onion Skin, Diff; shortcuts: a/r/u; atomic backups + undo)
playright review
playright review --json          # machine-readable manifest for AI agents
```

---

<a id="visual-review"></a>

## Visual Review UI (`playright review`)

<p align="center">
  <img src="./docs/assets/visual-review-ui.svg" alt="PlayRight Visual Review UI showing 4 comparison modes (Side-by-Side, Swipe, Onion Skin, Diff), keyboard shortcuts (a/r/u), atomic backups, and --json agent mode." width="100%" />
</p>

Review, approve, reject, or undo visual regression diffs from `toMatchScreenshot()` / `toHaveScreenshot()` in a zero-dependency local web studio — no Percy, Chromatic, or external SaaS upload required:

- **4 Inspection Modes**: Switch instantly with `1` **Side-by-Side**, `2` **Swipe** (interactive divider handle), `3` **Onion Skin** (opacity slider), and `4` **Diff** (perceptual YIQ pixel delta highlight).
- **Keyboard-First Triage & Safe Undo**: Press `a` to **Accept** (atomically promotes the actual capture over the baseline after saving a backup), `r` to **Reject** (keeps baseline untouched), `u` to **Undo** any decision instantaneously, and `j` / `k` to step through diffs.
- **Workspace-Confined & Agent-Ready**: Loopback-only HTTP server with CSRF token protection and strict workspace path confinement; pass `--json` to emit a machine-readable diff manifest for AI agents and CI checks.

```bash
playright review                     # launch local UI and open browser
playright review test-results --no-open --port 4173
playright review --json              # machine-readable manifest of pending/resolved diffs
```

---

<a id="ai-native-loop"></a>

## Self-Healing Locators (`playright fix`) & Flake Diagnosis

<p align="center">
  <img src="./docs/assets/agent-native-loop.svg" alt="PlayRight AI-native testing loop showing 8-category Flake Diagnosis, playright fix ARIA near-match self-healing with unified diff preview, and the built-in 26-tool multi-session MCP server." width="100%" />
</p>

- **Automatic 8-Category Flake Diagnosis**: Every failing test is automatically classified (`locator-not-found`, `timing-race`, `network-error`, `assertion-mismatch`, `console-exception`, `navigation-failed`, `strict-mode-violation`, `timeout`) with evidence drawn from buffered console logs, failed network requests, and DOM snapshots across `terminal`, `agent`, `json`, `html`, and `junit` reporters.
- **Self-Healing Locators (`playright fix`)**: When a UI label, test ID, or button copy changes, PlayRight ranks live ARIA/DOM near-matches from the failure capsule, renders a unified diff, and patches your spec atomically inside the workspace:

```bash
playright fix --dry-run                       # inspect ranked locator suggestions & unified diff
playright fix --apply --min-confidence 0.80   # apply high-confidence heals atomically
playright fix --json                          # structured suggestions for coding agents
```

---

<a id="remote-and-ios"></a>

## Remote Daemon (TCP / SSH) & macOS iOS Simulator Safari

<p align="center">
  <img src="./docs/assets/remote-and-ios.svg" alt="PlayRight Remote TCP/SSH Daemon offloading browsers to a remote host and macOS Xcode iOS Simulator Safari control via playright ios and --engine ios-safari." width="100%" />
</p>

- **Remote Daemon Offload (`--listen` / `--remote` / `daemon connect ssh://...`)**: Run the browser fleet on a headless Linux box or CI runner while keeping your laptop completely silent. Protected by a `0600` shared token with constant-time verification and automatic SSH tunnel management:

```bash
# On the remote host (loopback by default; add --allow-remote-bind for LAN/VPC)
playright daemon start --listen 127.0.0.1:9229

# On your local machine — open an SSH tunnel or target a remote daemon directly
playright daemon connect ssh://user@build-box:9229
PLAYRIGHT_REMOTE=tcp://127.0.0.1:9229 playright test
```

- **Native macOS iOS Simulator Safari (`playright ios` & `--engine ios-safari`)**: Drive real Xcode iOS Simulators and Mobile Safari via `xcrun simctl` with mobile viewport, touch events, and iOS user-agent — zero Appium required (Linux returns a clean `UnsupportedByEngine` error):

```bash
playright ios list                                        # list simulators (booted first)
playright ios boot "iPhone 16 Pro"                        # boot and wait until ready
playright ios open http://localhost:3000                  # open URL in Mobile Safari
playright ios screenshot ./ios-home.png                   # capture Simulator screen
playright open http://localhost:3000 --engine ios-safari  # or set engine: 'ios-safari' in config
```

---

<a id="migration-ci-docs"></a>

## Drop-in Migration, GitHub Actions & Documentation

- **Read-Only Compatibility Audit (`playright migrate --report`)**: Score any existing Playwright repository before changing a single line — detects supported APIs, flags unsupported features (e.g. Firefox or Component Testing), and outputs Markdown or `--json`.
- **Official Composite GitHub Action ([`action.yml`](action.yml))**: SHA-256 verified install, automatic `~/.playright/browsers` caching, and one-line test execution (full guide in [`docs/ci-github-actions.md`](docs/ci-github-actions.md)):

```yaml
- uses: karibew/Playright@v1.4.0
  with:
    cache-browsers: "true"
    audit: "all"
    impacted: "true"
    base-ref: "origin/main"
    step-summary: "true"
    run: "--reporter=github --shard=1/4"
```

- **Built-in Viewers, Docs Site & Reproducible Benchmarks**:
  - `playright show-report` — serve self-contained HTML test reports locally
  - `playright show-trace <trace.zip>` — inspect Playwright Trace Viewer v7 archives locally
  - `playright test --ui` / `--debug` / `playright codegen` — interactive UI Mode, step debugger (`page.pause()`), and code generator
  - Static documentation site (`docs/site/`, built via `node scripts/build-docs.mjs`) and reproducible release benchmarks (`scripts/benchmark-release.mjs` → `docs/benchmarks/`)

---

<a id="quality-gates-and-ci-turbo"></a>

## Quality Gates, Matrix Visual Review, Time-Travel Debugging & Autonomous QA (`v0.6.0`–`v0.9.0`)

<p align="center">
  <img src="./docs/assets/v06-v07-capabilities.svg" alt="PlayRight v0.6–v0.7 capabilities: built-in accessibility/performance/security quality gates, flake scoring and instant watch mode, autonomous explore and generate QA commands, and 4-layer --impacted smart test selection with deterministic mock vaults." width="100%" />
</p>

- **Built-in Quality Gates (`--audit=a11y,perf,security|all`)**: Zero-dependency dual-engine assertions (`toPassAccessibilityAudit` with 16 WCAG 2.1 rules + Shadow DOM + CSS Color 4 contrast, `toMeetPerformanceBudget` for CWV CLS/LCP/FCP/TTFB, and `toPassSecurityAudit` with 8 passive checks and secret redaction).
- **Flake History, Quarantine & Instant Watch (`playright flakes`, `--quarantine`, `--watch`)**: Atomic `0600` `.playright/history.jsonl` flake scoring (0–100), git `first_flaky_sha` blame, automatic `READY TO UNQUARANTINE` detection after 5 clean passes, and hot-daemon watch-on-save.
- **Smart Test Selection & Deterministic Mock Vault (`--impacted`, `playright mock`, `--mock`)**: 4-layer git/import/route/config test selection backed by `.playright/impact-map.json`, plus canonicalized, secret-redacted `.mock.json` API replay vaults with `playright mock verify` leak scanning.
- **Cross-Viewport & Theme Matrix (`--matrix`) & Unified Matrix Grid (`playright review`) (`v0.8.0`)**: Run specs across `desktop,mobile x light,dark x chromium,webkit` on the warm daemon (64-cell cap, graceful non-macOS WebKit skip, collision-free baselines) and inspect viewport × theme × engine diffs side-by-side in `playright review` `[5] Matrix Grid` (CSP-hardened, zero-`innerHTML`, keyboard `a`/`r`/`u`/`j`/`k`/`1-5`/`c`, `--json`).
- **Time-Travel Debugger & Redacted "Copy Prompt for AI" (`playright show-trace`) (`v0.9.0`)**: Frame-by-frame scrubber with synchronized screenshots, locator highlight bounding-box overlays, DOM/ARIA snapshots, console, and network events, plus 1-click secret-scrubbed Markdown prompt export.
- **Unified Regression Diff Engine (`playright compare <base> <head>`) (`v1.1.0`)**: Compares two test result directories or `results.json` files across status regressions, fixed/added/removed tests, flaky transitions (`--ignore-flaky`), duration regressions, WCAG a11y / CWV performance / passive security audit diffs (`playright-audit.json`), and visual diffs (`.playright-visual.json`), with secret redaction, `--json` / `--markdown` / atomic `0600` `--out <path>` output, and `--fail-on-regression` CI gating.
- **Mission Control v2 (`playright watch`) (`v1.2.0`)**: Token-authenticated, CSP-hardened (`X-Frame-Options: DENY`, zero-`innerHTML`, loopback `Host` DNS-rebinding guard) live dashboard for all running agent sessions — featuring interactive URL navigation (`http://`/`https://`-validated), keyboard press quick-bar, Pin/Unpin controls, secret-redacted `Refs` / `Console` / `Network` / `Export Spec` inspector tabs, and 1-click **Copy Spec** + **Copy Prompt for AI**.
- **Turnkey CI & PR Summary (`playright ci-summary`, `action.yml` v2) (`v1.4.0`)**: Offline aggregator combining `results.json`, `playright-audit.json`, `.playright-visual.json`, `.playright-heal.json`, and optional `--base` regression diff into secret-redacted `--json` / `--markdown`, atomic `0600` `--out <path>`, and `$GITHUB_STEP_SUMMARY` (`--step-summary`, symlink-safe) with `--fail-on-regression` gating.
- **Autonomous QA (`playright explore` & `playright generate`) (`v0.6.2`–`v0.9.0`)**: Same-origin BFS bug hunter with `--audit`, dual-engine YIQ visual drift (`--engines chromium,webkit`), `0600` redacted WebP bug captures (`--capture-bugs`), XSS-safe HTML reports, and `--emit-tests`; paired with `playright generate` (deterministic EN/FR default + opt-in `--llm` / `--llm-model` with Anthropic/OpenAI/Ollama, strict URL/size/timeout guardrails, API key redaction, and allowlisted live-verified codegen):

```bash
playright test --audit=all                         # enforce WCAG 2.1, CWV budgets & passive security
playright flakes && playright test --quarantine    # score flakes and isolate quarantined CI failures
playright test --watch                             # instant targeted re-run on warm playrightd
playright test --matrix                            # desktop,mobile x light,dark x chromium,webkit
playright review                                   # visual review studio with [5] Matrix Grid
playright show-trace test-results/app/trace.zip    # time-travel scrubber + redacted Copy Prompt for AI
playright compare base-results/ head-results/ --markdown --fail-on-regression
playright explore http://localhost:3000 --audit=all --engines=chromium,webkit --capture-bugs --emit-tests
playright generate "Open /login, sign in and verify dashboard" --llm --verify
playright test --impacted --mock=auto              # run only impacted specs with 0ms redacted mocks
playright mock verify                              # fail CI if any vault contains unredacted secrets
```

---

<a id="dual-engine"></a>

## Zero-Download Dual-Engine: Chromium + Native macOS `WKWebView`

<p align="center">
  <img src="./docs/assets/dual-engine-diff.svg" alt="PlayRight Dual-Engine diff pipeline comparing Chromium and macOS WKWebView rendering and catching a 60px Subscribe button layout shift via Rust YIQ diff in 12 ms." width="100%" />
</p>

On macOS, instead of downloading a ~400 MB third-party WebKit fork, PlayRight compiles a **`456 KB`** Swift 6 binary (`playright-webkit`, built automatically by `cargo build`) that runs system **`WebKit.framework`** and **JavaScriptCore** directly from the macOS `dyld` shared cache:

- **Zero Dock Icon & Zero Focus Stealing**: Runs with `NSApplication.setActivationPolicy(.prohibited)` in headless offscreen buffered `NSWindow` hosts so Safari layout, Retina `2.0x` fonts, CSS `:hover`, and `requestAnimationFrame` run cleanly without hijacking focus.
- **POSIX Shared Memory Ring (`12 ms` Retina Captures)**: `WKWebView.takeSnapshot` frames are copied as raw RGBA into a locked 4-slot 32 MB POSIX `shm_open` (`O_EXCL` + eager Darwin `shm_unlink`) ring—Rust reads, masks, overlays `@refs`, and encodes WebP with zero PNG/Base64 hops.
- **Genuine `isTrusted === true` Native Input & Modal-Free Uploads**: Synthesizes AppKit `NSEvent` pointer/keyboard events and hooks `WKUIDelegate` file panels so React 19 controlled inputs, Radix UI menus, `Escape` handlers, and `<input type="file">` uploads behave identically to a real Safari user.
- **Lazy Launch**: If you only use Chromium, `playright-webkit` never spawns (`0 MB` overhead). If you only use WebKit, Chromium never spawns (**`206.6 MB`** total WebKit tree RSS for 4 live contexts).

---

<a id="architecture"></a>

## Architecture, Memory Lifecycle & Hardening Guarantees

<p align="center">
  <img src="./docs/assets/architecture-pipeline.svg" alt="PlayRight system architecture diagram showing CLI, MCP, and @crewkit/playright clients connecting over a 0600 Unix socket to playrightd, managing Hot/Frozen/Cold tabs and dispatching across Chromium CDP and Swift 6 WKWebView." width="100%" />
</p>

<details>
<summary><strong>Production Hardening ("Béton" Guarantees — Verified by <code>hardening_acceptance.rs</code>)</strong></summary>

- **Least-Privilege Local Security**: Daemon runs with `umask(0o077)` and a `flock` singleton lock (`playrightd.lock`), forcing `0600` permissions on `playrightd.sock`, Auth Vault profiles, and serialized tab checkpoints while strictly validating session IDs against path traversal (`../evil`).
- **Lock-Free Telemetry & Deadlock-Free Crash Recovery**: `status`, `sessions list`, `console`, and `network` read through non-blocking `fast_sessions` snapshots. If Chromium or WebKit crashes mid-run (`SIGKILL`), monotonic `chromium_epoch` / `webkit_epoch` tracking demotes stale contexts cleanly and respawns the engine automatically on the next command without deadlocking.
- **Automatic Test Lease Reaping**: UDS client disconnections (including worker `SIGKILL`) immediately reap leased `test-*` contexts and release engine memory.
- **Leak-Free SHM Ring & Adaptive macOS Pressure**: WebKit SHM slots lock *before* capture, open with `O_CREAT | O_EXCL`, close FDs immediately after `mmap`, eagerly `shm_unlink` on Darwin, and survive `12+` consecutive ring wraparounds with **zero** leaked `/prwk_*` kernel entries. Under macOS memory pressure (`kern.memorystatus_vm_pressure_level`), `WARN` compresses `max_hot_tabs` and `CRITICAL` shrinks active renderers to `1`.
- **Fail-Fast Test Runner**: Mid-run worker crashes always return non-zero exit codes even if earlier specs passed, and daemon-managed `webServer` teardown kills the entire spawned process group (`-pgid`) to prevent zombie dev servers.

</details>

---

<a id="quickstart"></a>

## Quickstart & Complete CLI Reference

### 1. Install, Verify & Configure Zero-Friction Setup

```bash
# Native NPM / Bun install (resolves optional platform binary or SHA-256 verified binary)
bun add -d @crewkit/playright && bunx @crewkit/playright test
# Or with npm: npm i -D @crewkit/playright && npx @crewkit/playright test

# One-command Playwright codemod (rewrites specs, playwright.config.*, package.json scripts & CI workflows)
npx @crewkit/playright@latest codemod .

# Homebrew (using Formula/playright.rb) or local installer / source build
brew install --HEAD --formula ./Formula/playright.rb
# Or build & install directly from source (adds playright, playright-webkit, ~/.playright/sdk/test, and SKILL.md)
make install

# Zero-friction browser runtime setup, self-update, diagnostics & MCP client registration
playright install chromium   # downloads the chrome-headless-shell build pinned by this release (add --latest for CfT Stable); the first daemon start does it for you
playright upgrade            # upgrades playright CLI, WebKit helper, SDK & SKILL.md with SHA-256 verification
playright gc --dry-run       # preview reclaimable data by kind
playright gc                 # reclaim expired and orphaned data
playright doctor             # verifies Chromium, WebKit helper, 0700 socket path (<=100B), Auth Vault, SDK & JS runtime
playright mcp install        # wires Claude (~/.claude.json) & Cursor; supports --target windsurf or --config-path
```

Initialize a fresh project or migrate an existing Playwright suite in one command:

```bash
playright init --yes       # creates playright.config.ts, tests/example.spec.ts & links @crewkit/playright
playright codemod .        # rewrites specs, playwright.config.*, package.json, CI workflows & .gitignore
playright watch            # opens Live Mission Control web dashboard for all running agent tabs
```

### 2. Core CLI Cheat Sheet

Global flags on every command: `--session <id>` · `--json` · `--quiet` · `--timeout <ms>` · `--engine <chromium|webkit|ios-safari|both>` · `--headed` · `--strict-settle` · `--show-secrets` · `--remote <url>` · `--remote-token-file <path>`

| Command | Arguments & Key Flags | Purpose |
| :--- | :--- | :--- |
| `open` | `<url> [--as <profile>] [--viewport WxH] [--no-snap]` | Claim/rehydrate isolated context, load Auth Vault profile, navigate, smart-settle, snap |
| `snap` | `[--full] [--raw] [--cached] [--no-som] [--out <path>]` | Capture SoM WebP frame + refresh `@refs` (`--out` resolves relative to caller CWD) |
| `watch` | `[--port <n>] [--no-open]` | Launch Mission Control v2 dashboard: live takeover (URL nav, click/fill/press, pin/unpin), redacted Refs/Console/Network/Export Spec inspector & Copy Prompt for AI |
| `click` | `<target> [--button left\|right\|middle] [--dbl] [--force] [--snap]` | Click `@ref` or locator with 6-step actionability & 5-point hit-test |
| `fill` | `<target> <value> [--clear \| --no-clear] [--snap]` | Clear and fill controlled inputs (`input` + `change` safe for React/Vue) |
| `type` | `<target> <text> [--delay <ms>] [--snap]` | Key-by-key typing (`keyDown`/`char`/`keyUp`) for command palettes & autocomplete |
| `press` | `<key> [--target <ref>] [--snap]` | Dispatch key chords (`Enter`, `Escape`, `Meta+k`, `Shift+Tab`) |
| `select` | `<target> <value_or_label> [--snap]` | Select `<option>` by value or visible label |
| `check` / `uncheck` | `<target> [--snap]` | Idempotently toggle checkbox or switch state |
| `hover` | `<target> [--snap]` | Move pointer to element center for hover menus & tooltips |
| `scroll` | `[--dir down\|up\|left\|right] [--px <n>] [--to <target>] [--snap]` | Scroll viewport or nearest scrollable container |
| `upload` | `<target> <file_path...> [--snap]` | Attach local files directly to `<input type="file">` without OS dialogs |
| `wait` | `[--text <str>] [--url <glob>] [--selector <sel>] [--ms <n>]` | Wait explicitly for text, route transitions, or selector visibility |
| `eval` | `<js_expression>` | Evaluate async JS (`await` supported) and return JSON |
| `back` / `forward` / `reload` | `[--snap]` | History navigation with HMR-aware Smart Settle |
| `do` | `'<step1>' '<step2>' ... [--snap]` | Execute batched steps sequentially in 1 IPC round-trip |
| `auth` | `save <name> \| login <name> <url> [--wait-url <glob>] \| use \| list \| rm` | Snapshot, capture via human-in-the-loop browser login, inject (`--as`), or delete vaults (`0600`) |
| `console` / `network` | `[--errors] [--clear] [--limit <n>]` | Query buffered console or network logs (`--errors` filters `>= 400` / exceptions) |
| `sessions` | `list \| close [<id>\|--all] \| pin \| unpin` | Inspect session states (`HOT`/`FROZEN`/`COLD`), RSS footprint, pin or close tabs |
| `status` | `[--json]` | Inspect `playrightd` PID, uptime, Chromium/WebKit PIDs, RSS & tab counts |
| `top` | `[--once] [--watch] [--json]` | Live resource monitor for daemon, browsers, web servers, sessions & test workers |
| `daemon` | `start [--listen <host:port>] [--allow-remote-bind] \| connect <ssh://...> \| stop \| restart \| logs` | Local or remote TCP/SSH daemon supervision and log tailing (use `--headed` on start/restart for visible windows) |
| `ios` | `list \| boot \| shutdown \| open \| screenshot` | Manage macOS Xcode iOS Simulator devices, Mobile Safari, and captures (`--engine ios-safari`) |
| `init` | `[--yes] [--dir <path>]` | Scaffold `playright.config.ts`, example spec, and `@crewkit/playright` workspace link |
| `fix` | `[path] [--apply \| --dry-run] [--min-confidence <f>] [--json]` | Preview or apply self-healing locator fixes from the last test run |
| `codemod` | `[transform] [path] [--dir <path>] [--dry-run] [--keep-playwright]` | Automated codemod for specs, `playwright.config.*`, `package.json`, CI workflows & `.gitignore` |
| `migrate` | `[path] [--dir <path>] [--report] [--dry-run] [--keep-playwright] [--json]` | Migrate Playwright repo to `@crewkit/playright`, or run read-only compatibility audit with `--report` |
| `test` | `[paths...] [--workers <n>] [--matrix[=<spec>]] [--impacted] [--mock <mode>] [--audit <a11y,perf,security\|all>] [--quarantine] [--watch] [--grep <re>] [--grep-invert <re>] [--reporter <mode>] [--repeat-each <n>] [--last-failed] [--only-changed [ref]] [--list] [--fail-on-flaky-tests] [--pass-with-no-tests] [-x \| --max-failures <n>] [--global-timeout <ms>] [--forbid-only] [-u]` | Run `@crewkit/playright` `.spec.ts` suites against warm daemon contexts (matrix, impact selection, mocks, quality gates, quarantine, watch-on-save) |
| `flakes` | `[report\|quarantine\|unquarantine\|list-quarantine\|reset] [--limit <n>] [--all] [--json]` | Inspect local flake scores, first-flaky commits, and manage `.playright/quarantine.json` |
| `mock` | `<list\|inspect\|verify\|clean> [--mock-dir <path>] [--json]` | Inspect `.playright/mocks/` replay vaults and scan for unredacted secrets (`verify`) |
| `explore` | `<url> [--as <profile>] [--max-pages <n>] [--max-depth <n>] [--audit <gates>] [--engines <list>] [--capture-bugs] [--include/--exclude <glob>] [--emit-tests <spec>] [--out-dir <dir>] [--fail-on-bugs]` | Autonomously crawl a site on `playrightd` with quality gates, dual-engine YIQ visual drift, redacted WebP bug captures, and smoke spec emission |
| `generate` | `"<prompt>" [--url <url>] [--as <profile>] [--llm] [--llm-model <m>] [-o <out.spec.ts>] [--plan-only] [--verify]` | Compile a natural-language journey into a live-verified, zero-AI-runtime `@crewkit/playright` spec (deterministic EN/FR default; opt-in `--llm`) |
| `review` | `[path] [--host <host>] [--port <port>] [--no-open] [--json]` | Open local Visual Review UI (Side-by-Side, Swipe, Onion Skin, Diff, `[5] Matrix Grid`; shortcuts `a`/`r`/`u`; atomic backups + undo; `--json`) |
| `compare` | `<base> <head> [--json] [--markdown] [--out <path>] [--fail-on-regression] [--perf-threshold-pct <f>] [--duration-threshold-pct <f>] [--min-duration-delta-ms <n>] [--ignore-flaky]` | Compare two result dirs or `results.json` runs across status, duration, CWV perf, WCAG a11y, security & visual diffs with secret redaction |
| `ci-summary` | `[results_dir] [--base <base_dir>] [--title <title>] [--json] [--markdown] [--out <path>] [--step-summary] [--fail-on-regression]` | Offline PR & `$GITHUB_STEP_SUMMARY` aggregator for test results, audits, visual diffs, self-healing suggestions & optional `--base` regressions |
| `show-report` | `[report-dir] [--host <host>] [--port <port>]` | Serve a self-contained HTML test report generated by `--reporter=html` |
| `show-trace` | `<trace.zip> [--host <host>] [--port <port>]` | Open local Time-Travel Debugger for Trace Viewer v7 `.zip` archives (frame scrubber, locator highlight overlay, 1-click redacted "Copy Prompt for AI") |
| `merge-reports` | `<blob-dir> [--reporter <mode>]` | Merge sharded `blob` reporter archives into unified terminal/HTML/JUnit/JSON reports |
| `codegen` | `[url] [-o <out.spec.ts>] [--as <profile>]` | Interactive headful code generator producing clean `@crewkit/playright` specs |
| `export-test` | `[out.spec.ts] [--session <id>] [--name <title>] [--no-assertions]` | Compile exploratory session actions into clean TypeScript E2E specs |
| `record` | `<url> [-o <out.spec.ts>] [--as <profile>] [--name <title>]` | Interactive headful browser recording straight into `@crewkit/playright` |
| `diff-engines` | `[--url <url>] [--as <profile>] [--viewport WxH] [--threshold <f>] [--out-dir <path>]` | Run Chromium vs macOS `WKWebView` visual + bounding-box parity diff |
| `install` | `[chromium\|chrome-headless-shell\|webkit\|all] [--force] [--dry-run] [--latest]` | Download & verify the managed `chrome-headless-shell` build pinned by this release into `~/.playright/browsers` (`--latest`: Chrome for Testing's current Stable instead); also checks macOS WebKit |
| `upgrade` | `[--version <tag\|latest>] [--check] [--force]` | SHA-256 verified self-update for CLI binary, WebKit helper, `@crewkit/playright` SDK & skill |
| `gc` | `[--dry-run] [--json]` | Apply [disk retention](ARCHITECTURE.md#63-disk-retention) across this runtime’s recorded outputs |
| `doctor` | `[--headed] [--json]` | Show managed disk usage and run 8 health checks (`runtime_dir` `0700` `<=100B`, daemon, Chromium, WebKit, SDK, JS runtime, Auth Vault, MCP/skill) |
| `mcp` | `--stdio \| install [--target <all\|claude\|cursor\|windsurf>] [--config-path <path>] [--print]` | Start embedded stdio MCP server or idempotently wire PlayRight into MCP client configs |

### 3. Automatic Multi-Agent Session Isolation

Every terminal, IDE agent, or subagent receives strict cookie/storage/`@ref` isolation automatically—zero manual flags required:

`--session <id>` → `PLAYRIGHT_SESSION` → `AGENT_SESSION_ID` / `CLAUDE_SESSION_ID` / `CODEX_THREAD_ID` → `SHA-256(tty, terminal session id)` (`tty-<12hex>`) → `"default"`

---

<a id="mcp-skill"></a>

## Built-in MCP Server (`26` Multi-Session Tools) & Agent Skill

Point Claude Code, Cursor, Windsurf, or any MCP client directly at the `playright` binary automatically with `playright mcp install` (or `--config-path <file>` / `--print`)—no separate Node wrapper package required:

```json
{
  "mcpServers": {
    "playright": {
      "command": "playright",
      "args": ["mcp", "--stdio"]
    }
  }
}
```

**Exposed Async MCP Tool Surface (`26` tools, multi-session & multi-tab, strict `http://`/`https://` URL validation & secret redaction)**:
- **Sessions (4)**: `browser_session_create` · `browser_session_list` · `browser_session_close` · `browser_session_pin`
- **Tabs (4)**: `browser_tab_new` · `browser_tab_list` · `browser_tab_select` · `browser_tab_close`
- **Navigation, Actions, Batching & Waits (10)**: `browser_navigate` · `browser_snapshot` · `browser_click` · `browser_fill` · `browser_type` · `browser_press` · `browser_batch` · `browser_wait_for` · `browser_evaluate` · `browser_screenshot`
- **Telemetry, Audits & Export (5)**: `browser_console` · `browser_network` · `browser_audit` · `browser_export_test` · `browser_ai_prompt`
- **Native E2E Test & Self-Healing (3)**: `test_run` · `test_get_failure_capsule` · `test_heal_and_verify`

For shell-capable coding agents (Claude Code, Codex, Antigravity), install [`skills/playright/SKILL.md`](skills/playright/SKILL.md) to enforce the 1-turn batch + Auth Vault + Telemetry Delta + `.webp` inspection workflow.

---

<a id="playwright-compatibility"></a>

## Playwright API Compatibility

Per-API parity of `@crewkit/playright` (v1.6.0, cross-checked against [`packages/test/src/types.ts`](packages/test/src/types.ts), the test runner, and both engines) to help evaluate a migration from `@playwright/test`:

| Area | API | Status | Notes & Open Issues |
| :--- | :--- | :--- | :--- |
| **Locators** | `locator`, `getByRole`, `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`, `getByTestId`, `selectors.setTestIdAttribute()`, `.filter()`, `.and()`, `.or()`, `.first()`, `.last()`, `.nth()`, `.count()`, `.all()`, `.boundingBox()`, `.evaluate()`, `.evaluateAll()` | **Supported** | All `ByRoleOptions` (`name`, `exact`, `checked`, `disabled`, `expanded`, `includeHidden`, `level`, `pressed`, `selected`) and `has`/`hasNot`/`hasText`/`hasNotText` filters. |
| **Locators** | `click`, `dblclick`, `fill`, `clear`, `press`, `pressSequentially`, `selectOption`, `check`, `uncheck`, `setChecked`, `hover`, `focus`, `blur`, `tap`, `selectText`, `highlight`, `scrollIntoViewIfNeeded`, `setInputFiles`, `dragTo`, `waitFor`, `textContent`, `innerText`, `innerHTML`, `allTextContents`, `allInnerTexts`, `inputValue`, `getAttribute`, `ariaSnapshot`, `isVisible`, `isHidden`, `isEnabled`, `isDisabled`, `isEditable`, `isChecked` | **Supported** | Includes `modifiers`, `button`, `clickCount`, `force`, `noWaitAfter`, `{ label \| value \| index }` options, and in-memory `FilePayload` uploads. |
| **Locators** | `JSHandle`, `ElementHandle`, `evaluateHandle`, `page.$` / `$$` / `$eval` / `$$eval` / `waitForSelector`, `frame.$` / `$$` / `$eval` / `$$eval` / `waitForSelector`, `locator.elementHandle(s)` / `evaluateHandle` | **Supported** | Full remote `JSHandle` & `ElementHandle` lifecycle (including passing handles as direct or nested evaluation arguments) across Chromium (CDP) and WebKit. |
| **Locators** | `page.addLocatorHandler()`, `removeLocatorHandler()` | **Supported** | Supports `noWaitAfter`, `times`, and automatic re-triggering before locator actions. |
| **Page** | `goto`, `reload`, `goBack`, `goForward`, `url`, `title`, `content`, `setContent`, `evaluate`, `addInitScript`, `addScriptTag`, `addStyleTag`, `waitForURL`, `waitForLoadState`, `waitForFunction`, `waitForTimeout`, `setDefaultTimeout`, `setDefaultNavigationTimeout`, `setViewportSize`, `viewportSize`, `bringToFront`, `opener`, `workers`, `close`, `isClosed`, `fill`, `dragAndDrop` | **Supported** | `waitUntil`: `'load'` (default), `'domcontentloaded'`, `'commit'`, `'networkidle'`, `'smart'`. |
| **Page** | `page.pdf()` | **Partial** | Chromium only (WebKit rejects with `UnsupportedByEngine`). |
| **Page** | `page.emulateMedia()` | **Supported** | Chromium and WebKit: `media`, `colorScheme`, `reducedMotion`, `forcedColors`, `contrast`. |
| **Page** | `page.screenshot()`, `locator.screenshot()` | **Supported** | Supports `fullPage`, `path`, `type` (`'png'` \| `'jpeg'`), `quality`, `clip`, `omitBackground`, `mask`, `maskColor`, `animations`, `caret`, and `scale`. |
| **Page** | `exposeFunction()`, `exposeBinding()` | **Supported** | Supported on both `page` and `context` across Chromium and WebKit, including `{ handle: true }` and `{ context, page, frame }` source. |
| **Input** | `keyboard` (`press`, `type`, `down`, `up`, `insertText`), `mouse` (`move`, `down`, `up`, `click`, `dblclick`, `wheel`) | **Supported** | Real RPC-backed input on both Chromium and WebKit. |
| **Events & Dialogs** | `page.on` / `once` / `off` / `waitForEvent` (`dialog`, `filechooser`, `popup`, `download`, `close`, `console`, `pageerror`, `worker`, `request`, `response`, `requestfinished`, `requestfailed`, `frameattached`, `framenavigated`, `framedetached`) | **Supported** | `ConsoleMessage.args()` (`JSHandle[]`) and `.location()` (0-based line/column) populated on Chromium and WebKit; live frame lifecycle events supported. |
| **Downloads** | `Download` (`url`, `suggestedFilename`, `path`, `saveAs`, `failure`, `createReadStream`, `delete`, `cancel`) | **Supported** | `suggestedFilename()` is sanitized for safe path joining (see [Platform Support & Known Limits](#platform-limits)). |
| **Frames** | `frameLocator()`, `locator.contentFrame()`, `page.mainFrame()`, `page.frames()`, `page.frame()`, `frame.{evaluate, goto, waitForLoadState, content, title, parentFrame, childFrames, isDetached}` | **Supported** | Nested `frameLocator`, same-origin, and cross-origin iframes (CDP OOPIF + WebKit `WKFrameInfo`) with live frame tree tracking. |
| **Network** | `page.route` / `unroute` / `unrouteAll`, `context.route` / `unroute` / `unrouteAll`, `route.{fulfill,abort,continue,fallback,fetch}`, `waitForRequest`, `waitForResponse` | **Supported** | Full CDP interception on Chromium; on macOS 14+ WebKit uses a per-context loopback HTTP/CONNECT/WebSocket proxy (`WKWebsiteDataStore.proxyConfigurations`) covering images, scripts, stylesheets, `<form>` POSTs, `sendBeacon`, `EventSource`, workers, subframes, and navigations (macOS < 14 falls back to the JS wrapper). |
| **Network** | `request` fixture, `page.request`, `context.request`, `playwright.request.newContext()` (`get`, `head`, `post`, `put`, `patch`, `delete`, `fetch`, `storageState`, `dispose`) | **Supported** | `context.request` / `page.request` share browser context cookies; `request` fixture has its own jar. |
| **Network** | `page.routeWebSocket()`, `context.routeWebSocket()`, `page.routeFromHAR()`, `context.routeFromHAR()`, `recordHar` / `use.recordHar` | **Supported** | Dual-engine WebSocket interception (`send`, `close`, `onMessage`, `onClose`, `connectToServer()`) and HAR 1.2 replay & recording (`.har` and `.zip`, `update`, `notFound`, `url`, `mode`, `content`). |
| **Browser & Context** | `browser` (`newContext`, `newPage`, `contexts`, `browserType`, `version`, `isConnected`), `context` (`newPage`, `pages`, `serviceWorkers`, `on` / `once` / `off` / `waitForEvent` for `'page' \| 'close' \| 'request' \| 'response' \| 'requestfinished' \| 'requestfailed' \| 'console' \| 'weberror' \| 'serviceworker'`, `cookies`, `addCookies`, `clearCookies`, `addInitScript`, `setOffline`, `setGeolocation`, `setExtraHTTPHeaders`, `close`) | **Supported** | `use.extraHTTPHeaders`, `use.ignoreHTTPSErrors`, `use.viewport`, `use.deviceScaleFactor`, `use.locale`, `use.timezoneId`, `use.colorScheme`, `use.offline`, `use.geolocation`, `use.userAgent`, `use.isMobile`, `use.hasTouch`, `use.httpCredentials`, `use.javaScriptEnabled` supported (`setOffline` and `httpCredentials` work on Chromium and macOS 14+ WebKit via the native context proxy; `setGeolocation`/`userAgent`/`isMobile`/`hasTouch` are Chromium-only and WebKit rejects unsupported ones with `UnsupportedByEngine`). |
| **Browser & Context** | `context.storageState()` | **Supported** | Saves/restores cookies, `localStorage`, and optional IndexedDB (`indexedDB: true`) across Chromium and WebKit. |
| **Browser & Context** | `context.grantPermissions()`, `clearPermissions()`, `context.newCDPSession(page)` | **Partial** | `grantPermissions()` / `clearPermissions()` supported on Chromium and WebKit; `newCDPSession()` is Chromium only (WebKit rejects with `UnsupportedByEngine`). |
| **Browser & Context** | `use.launchOptions`, `use.channel`, `browser.newBrowserCDPSession()`, `browser.startTracing()` / `stopTracing()` | **Partial** | Supported on Chromium (`channel` resolves installed Chrome/Edge/Chromium builds, `launchOptions` supports `args`, `ignoreDefaultArgs`, `devtools`, `env`, `proxy`, `slowMo`, `timeout`, and `newBrowserCDPSession` / `startTracing` use browser-level CDP; WebKit rejects browser-level CDP/tracing with `UnsupportedByEngine`). |
| **Clock** | `page.clock`, `context.clock` (`install`, `fastForward`, `pauseAt`, `resume`, `runFor`, `setFixedTime`, `setSystemTime`) | **Partial** | Applies to open top documents and documents loaded after `install()`; already-loaded iframes keep the real clock. |
| **Assertions (`expect`)** | Web-first matchers (`toBeVisible`, `toBeHidden`, `toBeEnabled`, `toBeDisabled`, `toBeChecked`, `toBeFocused`, `toBeEmpty`, `toBeAttached`, `toBeEditable`, `toBeInViewport`, `toHaveText`, `toContainText`, `toHaveValue`, `toHaveValues`, `toHaveAttribute`, `toHaveClass`, `toHaveCount`, `toHaveId`, `toHaveCSS`, `toHaveJSProperty`, `toHaveRole`, `toHaveAccessibleName`, `toHaveAccessibleDescription`, `toHaveAccessibleErrorMessage`, `toHaveURL`, `toHaveTitle`, `toMatchScreenshot`, `toHaveScreenshot`, `toBeOK`) | **Supported** | Full web-first & WAI-ARIA 1.2 matcher parity across Chromium and WebKit. |
| **Assertions (`expect`)** | `expect.soft`, `expect.poll`, `expect.soft.poll`, `expect(fn).toPass()`, `expect.extend()`, `mergeExpects()`, `.not`, asymmetric matchers (`any`, `anything`, `objectContaining`, `arrayContaining`, `stringContaining`, `stringMatching`, `closeTo`, `expect.not.*`) | **Supported** | Supports custom failure messages and multi-element array matchers on `toHaveText` / `toContainText`. |
| **Assertions (`expect`)** | Generic matchers (`toBe`, `toEqual`, `toStrictEqual`, `toContain`, `toContainEqual`, `toMatch`, `toMatchObject`, `toBeTruthy`, `toBeFalsy`, `toBeNull`, `toBeUndefined`, `toBeDefined`, `toBeNaN`, `toBeInstanceOf`, `toHaveProperty`, `toBeGreaterThan`, `toBeGreaterThanOrEqual`, `toBeLessThan`, `toBeLessThanOrEqual`, `toBeCloseTo`, `toHaveLength`, `toThrow`, `toThrowError`, `toMatchSnapshot`) | **Supported** | Full Jest/Playwright generic value matcher parity (including `expect.soft`, `expect.poll`, and `.not`). |
| **Assertions (`expect`)** | `toPassAccessibilityAudit()`, `toMeetPerformanceBudget()`, `toPassSecurityAudit()`, `--audit=a11y,perf,security` | **Supported** | Zero-dependency dual-engine (Chromium + WebKit) WCAG 2.1 accessibility, Core Web Vitals / transfer performance budgets, and passive security & privacy quality gates. |
| **Assertions (`expect`)** | `toMatchAriaSnapshot()` | **Supported** | Full YAML 1.2 templates and `.aria.yml` snapshot files (with `--update-snapshots` regex preservation). |
| **Test Runner & Fixtures** | `test`, `test.describe` (`skip`, `only`, `fixme`, `serial`, `parallel`, `configure`), `test.skip`, `test.only`, `test.fixme`, `test.step`, `test.use`, `test.setTimeout`, `test.slow`, `test.info`, `beforeAll`, `afterAll`, `beforeEach`, `afterEach`, tags & annotations, `test.extend()`, `mergeTests()`, `TestInfo` (`attach`, `outputPath`, `snapshotPath`, `skip`, `duration`, `retry`, `workerIndex`, `parallelIndex`, `repeatEachIndex`) | **Partial** | Worker fixtures are shared across compatible registrations in a worker process. Separate fixture pools in that process share JavaScript globals. `test.slow()` at file/`describe` level applies to tests declared after it. |
| **Config & CLI** | `defineConfig`, `devices`, `projects` (`dependencies`, `testMatch`, `testIgnore`, `grep`, `grepInvert`, `repeatEach`), `globalSetup`, `globalTeardown`, `webServer` (single or array), `retries`, `workers`, `fullyParallel`, `forbidOnly`, `maxFailures`, `globalTimeout`, `shard` / `--shard`, `reportSlowTests`, `captureGitInfo`, `metadata`, `snapshotPathTemplate`, `preserveOutput`, `tsconfig`, `--last-failed`, `--only-changed`, `--list`, `--fail-on-flaky-tests`, `--pass-with-no-tests`, `-x`, `-u` | **Supported** | `reportSlowTests` emits `::notice` annotations in `github` reporter; `captureGitInfo` populates `metadata.gitCommit` / `gitDiff`. |
| **Reporters** | `terminal`, `list`, `agent`, `json`, `junit`, `github`, `blob`, `html`, `null`, `playright merge-reports`, `playright show-report` | **Partial** | `blob` + offline `playright merge-reports` and self-contained `html` reporter + `playright show-report` supported; the `line` reporter prints numbered results at completion and `dot` maps to `terminal`. |
| **Video** | `use.video`, `browser.newContext({ recordVideo })`, `page.video()` (`path`, `saveAs`, `delete`) | **Supported** | Dual-engine `.webm` recording (`off`, `on`, `retain-on-failure`, `on-first-retry`, `on-all-retries`, `size`) via CDP screencast on Chromium and periodic snapshot capture on WebKit; uses `ffmpeg` (VP8) when available with a pure-Rust EBML/WebM fallback, and attaches retained videos to `testInfo` / HTML reports. |
| **Traces** | `use.trace`, `context.tracing` (`start`, `startChunk`, `stopChunk`, `stop`, `group`, `groupEnd`), `playright show-trace` | **Supported** | Writes Playwright Trace Viewer v7 `.zip` archives (`on`, `retain-on-failure`, `on-first-retry`, `on-all-retries`, `retain-on-first-failure`) across Chromium and WebKit, with built-in local `playright show-trace` viewer. |
| **Tooling & Debugging** | `playright test --ui`, `playright test --debug`, `playright codegen`, `page.pause()`, component testing (`experimental-ct`) | **Partial** | Local UI Mode (`--ui`), `--debug`, `codegen`, and interactive `page.pause()` supported; component testing ([#75](https://github.com/karibew/Playright/issues/75)) is missing. |
| **Engines & Platforms** | Chromium (macOS & Linux), WebKit (macOS `WKWebView`), iOS Simulator Safari (macOS `ios-safari`), Firefox, Windows | **Partial** | Chromium is supported on macOS & Linux; WebKit and iOS Simulator Safari (`ios-safari`) are macOS-only (with native per-context HTTP proxy on macOS 14+); Firefox ([#86](https://github.com/karibew/Playright/issues/86), `Desktop Firefox` preset runs on Chromium) and Windows ([#85](https://github.com/karibew/Playright/issues/85)) are in the backlog. |

---

<a id="platform-limits"></a>

## Platform Support & Known Limits

The benchmark figures above were measured on Apple Silicon. Platform, engine, and runtime behavior details (see [Playwright API Compatibility](#playwright-compatibility) for per-API coverage):

| Area | Status |
| :--- | :--- |
| **Linux binary** | ~19 MB, dynamically linked against glibc (not a static binary). |
| **Chromium browser** | Headless runs use `chrome-headless-shell`: the full Chrome in `--headless=new` is about 1.6x slower with 3-4x the memory. With none installed, the first daemon start downloads the pinned build once into `~/.playright/browsers` (its archive SHA-256 is pinned per platform, for manual and automatic installs; `install --latest` builds are checked over HTTPS only; `PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1` to skip; a daemon isolated with `PLAYRIGHT_RUNTIME_DIR` never downloads but uses that shared build). Without it, PlayRight falls back to an installed Chrome/Chromium, and `playright doctor` says so. Each PlayRight release pins the exact build it installs and is tested against (`PINNED_CHROME_HEADLESS_SHELL_VERSION` in `crates/playright-cdp/src/launcher.rs`), so a lockfile fully determines the browser; bump it deliberately as part of a release. |
| **WebKit** | macOS only (system `WebKit.framework`). On Linux `--engine webkit` and WebKit projects are unavailable. |
| **Locale / timezone** | Emulated on Chromium and WebKit (`navigator.language`, `Intl`, `Date`, dedicated Web Workers, and `Accept-Language`). |
| **`emulateMedia`** | Chromium and WebKit: `media`, `colorScheme`, `reducedMotion`, `forcedColors`, `contrast`. |
| **`context.newCDPSession(page)`** | Chromium only (WebKit rejects with `UnsupportedByEngine`). Each session is attached to the page's target on its own, so domains it enables and `detach()` leave PlayRight's own session alone. Events produced by a command of the page reach the listeners before that command resolves; events the page produces on its own arrive within ~25 ms. The session ends with the page (at the latest when the test's context is released). |
| **`page.pdf()`** | Chromium only (WebKit rejects with `UnsupportedByEngine`). Renders with `print` CSS media by default; call `page.emulateMedia({ media: 'screen' })` beforehand for screen media. |
| **Response bodies** | For the response returned by `page.goto()` / `reload()`, `text()` and `body()` are the document as the browser shows it (`json()` parses a JSON document). For other responses, `response.text()` / `json()` / `body()` read the full body on Chromium while the page that made the request is still on the same document, and up to 8 MB on WebKit for `fetch` and `XMLHttpRequest` responses from the top document while it stays on that document. WebKit limits, in detail: a `fetch` body is read in the background and cut off when the stream is idle for 1.5 s or the read takes 2 s in all (the body is then unavailable); bodies still being read count against the 32 MB total as they arrive; an XHR with `responseType` `blob` or `document` keeps no body; and the 8 MB cap for a text or JSON XHR counts UTF-16 characters, not bytes. |
| **Navigation waits** | The test runner waits as Playwright does: `goto()` / `reload()` / `goBack()` / `goForward()` return at the `load` event, and a click or a press returns once the navigation it started has committed, without waiting for one the page starts later (the next auto-waiting assertion does). `use: { settleMode: 'smart' }`, or `goto(url, { waitUntil: 'smart' })` for one navigation, waits for the network and the DOM to go quiet as well. The agent CLI (`open`, `click`, `do`…) always uses the smart settle. |
| **Screenshots** | A missing baseline is written and the test **fails** on that first run, as in Playwright; `-u` accepts new baselines. |
| **`context.request` / `request` fixture** | Requests go out from the test process. `context.request` and `page.request` share cookies with the browser context, both ways; the `request` fixture and `playwright.request.newContext()` have their own cookie jar, as in Playwright. Calling `context.request` from inside a `page.route` handler can stall — use `route.fetch()` there. |
| **`@N` refs after hibernation** | Once a session was hibernated (or the daemon restarted) a ref is recovered by unique `(role, name)`, by a stable non-positional identity (`#id`, `data-testid`/`data-test`/`data-cy`/`data-qa`, form `[name]`, safe `a[href]`, or a non-positional descendant of a stable container), or by a unique `(anchor, role, name)` inside a stable container; a purely positional unnamed control or ambiguous namesake is refused with `STALE_REF` — run `snap` again. |
| **Blocked event loop** | A test whose body blocks the event loop (a synchronous loop) is killed past its timeout and retried in a new worker, as in Playwright, but only that test is rerun: for a test of a `serial` group, the earlier tests of the group are not rerun with it. `beforeAll` / `afterAll` hooks get the test timeout as their own budget. A test interrupted by `--max-failures` / `--global-timeout` is reported as `interrupted`; tests that never began are not listed. |
| **`test.slow()`** | At file or `describe` level it applies to the tests declared **after** the call in that scope. |
| **WebKit network layer** | On macOS 14+, each WebKit context runs an authenticated loopback HTTP/1.1+CONNECT+WebSocket proxy via `WKWebsiteDataStore.proxyConfigurations` (`allowFailover = false`), intercepting images, scripts, stylesheets, `<form>` POSTs, `sendBeacon`, `EventSource`, workers, subframes, and navigations below JavaScript without exposing `extraHTTPHeaders` or `httpCredentials` to page scripts for non-loopback `http://` hosts (including RFC 6761 `*.localhost`). Because macOS `Network.framework` hard-bypasses bare loopback hosts (`127.0.0.1`, `localhost`, `::1`), those — along with `https://` `fetch`/`XHR` and macOS < 14 — fall back seamlessly to the JS wrapper (`https://` `CONNECT` tunnels pass through transparently). |
| **Secrets in `extraHTTPHeaders` on WebKit** | The header values are kept out of reach of page scripts in the top document, but a service worker registered by the page sees them on the requests it handles (on Chromium too), and every server the page talks to receives them (as with Playwright). Do not put production credentials in `extraHTTPHeaders` when the page under test loads third-party code. |
| **Downloads** | `suggestedFilename()` is made safe to join to a directory (last path component, no control characters, no leading dot): a hostile `download="../../.zshrc"` becomes `_zshrc`. Playwright returns the raw name. |
| **Frames** | `page.frames()` / `page.frame()` cover both same-origin and cross-origin iframes with live `frameattached` / `framenavigated` / `framedetached` events (CDP OOPIF targets on Chromium; isolated-world `WKFrameInfo` tracking on WebKit). `page.clock` applies to the open top documents and to every document loaded after `install()`; iframes already loaded at that moment keep the real clock. |
| **Output redaction** | Human output hides secret-looking URL query values (`--show-secrets` prints them; MCP: `PLAYRIGHT_MCP_SHOW_SECRETS=1`). `--json` output, `eval` results, locator query values and exported code are never rewritten. Failure windows, capsules and test reports list failing requests by method, URL and status only — never their headers or post data, which are only returned on explicit request (`request.headers()`, `postData()`, `playright network`). |
| **Skill install** | The skill is installed in `~/.agents/skills/playright` and mirrored to Claude Code's config directory (`$CLAUDE_CONFIG_DIR/skills/playright`, else `~/.claude/skills/playright`) when that directory exists. With a custom `PLAYRIGHT_SKILLS_DIR` the mirror is skipped unless `PLAYRIGHT_CLAUDE_SKILLS_DIR` is set; a symlinked `SKILL.md` there is left alone. |
| **`github` reporter** | Prints the terminal report (or `list` if configured alongside it) plus `::error` annotations for failed tests, `::warning` for flaky tests, and `::notice` for slow tests (`reportSlowTests`, default `{ max: 5, threshold: 300_000 }`, `null` to disable), sent to stderr when a `json` / `junit` report holds stdout. |

---

<a id="workspace"></a>

## Workspace Structure & Specifications

```text
PlayRight/
├── Cargo.toml                          # Rust workspace manifest
├── action.yml                          # Official composite GitHub Action (SHA-256 install + cache)
├── Formula/                            # Homebrew multi-arch formula (playright.rb)
├── ARCHITECTURE.md                     # Wire protocol, isolation & Hot/Frozen/Cold contracts
├── crates/
│   ├── playright-protocol/             # MsgPack/JSON framing, commands, session ID validation
│   ├── playright-engine/               # Async BrowserEngine trait, Shadow DOM & locator JS AST
│   ├── playright-cdp/                  # Zero-port FD 3/4 CDP pipe transport & Chromium supervisor
│   ├── playright-vision/               # Set-of-Mark compositor, WebP encoding, YIQ perceptual diff
│   ├── playright-daemon/               # playrightd: LRU pool, smart settle, recorder, auth vault, TCP/SSH
│   ├── playright-webkit/               # macOS WebKit & iOS Simulator Safari engine: Swift helper, SHM frames
│   └── playright-cli/                  # Single binary (CLI, Mission Control, Visual Review UI, fix, migrate, 26-tool MCP, runner)
│       └── tests/                      # Consolidated acceptance, browser, lifecycle, runner & offline integration suites
├── swift/
│   └── playright-webkit/               # Swift 6 macOS WKWebView helper (JSON over UDS + POSIX SHM frames)
├── packages/
│   └── test/                           # @crewkit/playright SDK (locators, expect, fixtures, 9 reporters, runner, bin)
├── scripts/                            # Release benchmark harness, docs builder & GitHub Action installer
├── trials/
│   └── realistic-suite/                # Full Playwright parity dogfooding suite (171+ dual-engine tests)
├── skills/
│   └── playright/                      # SKILL.md agent operating manual
└── docs/
    ├── assets/                         # Bespoke dark-mode SVG visuals rendered in README.md
    ├── benchmarks/                     # Reproducible release benchmark reports
    ├── site/                           # Static documentation site source
    ├── ci-github-actions.md            # GitHub Actions CI & sharding guide
    └── specs/                          # Historical phase & parity specifications
```

The phase specs are the original design plans, kept as history: where they differ from the code (for example the WebKit helper's IPC), [ARCHITECTURE.md](ARCHITECTURE.md) and the acceptance tests describe what ships.

| Milestone | Scope & Deliverables | Specification |
| :--- | :--- | :--- |
| **Core Architecture** | Framing protocol (`'M'`/`'J'`), session resolution precedence, Hot/Frozen/Cold state machine, `config.toml` | [ARCHITECTURE.md](ARCHITECTURE.md) |
| **Phase 1 — Daemon & CLI** | `flock` auto-spawn, FD 3/4 CDP pipe, HMR smart settle, SoM WebP capsules, `playright do`, Auth Vault, `playright mcp` | [phase-1-core-daemon-and-agent-cli.md](docs/specs/phase-1-core-daemon-and-agent-cli.md) |
| **Phase 2 — `@crewkit/playright`** | Drop-in TS SDK (`0.72s` / 20 tests), `MutationObserver` waits, Rust YIQ `toMatchScreenshot`, Failure Capsules, `export-test`, `record` | [phase-2-e2e-test-runner-and-recorder.md](docs/specs/phase-2-e2e-test-runner-and-recorder.md) |
| **Phase 3 — Native WebKit** | `BrowserEngine` trait, `456 KB` Swift 6 helper, `12 ms` `takeSnapshot` + POSIX SHM capture, `isTrusted` `NSEvent`, `--engine both`, `diff-engines` | [phase-3-webkit-native-dual-engine.md](docs/specs/phase-3-webkit-native-dual-engine.md) |
| **Hardening Pass** | `umask 077` / `0600` locks, Shadow DOM & scoped `and`/`or`, `O_EXCL` SHM wraparound, UDS lease reaping, crash recovery | [hardening_acceptance.rs](crates/playright-cli/tests/hardening_acceptance.rs) |
| **Phase 4 — DX, Watch & Install** | `--headed` Chromium/WebKit, `playright watch` Mission Control, `auth login` takeover, `init`/`migrate`, `dist/` + `.d.ts`, CI/Release | [phase4_acceptance.rs](crates/playright-cli/tests/browser_chromium/phase4_acceptance.rs) |
| **Phase 5 — Zero-Friction & Enterprise Parity** | `install`, `doctor`, `mcp install`, `Formula/playright.rb`, nested `frameLocator`, interactive `dialog`, `popup`/multi-page, `storageState`, `dragTo` on Chromium & WebKit | [phase5_acceptance.rs](crates/playright-cli/tests/browser_chromium/phase5_acceptance.rs) |
| **Phase 6 — Native NPM, Codemod & Hardening** | `@crewkit/playright` soft-resolve wrapper, `@crewkit/playright-*` binaries, `playright codemod`, pure Node `node_modules` runner, daemon handshake & `upgrade` | [phase6_acceptance.rs](crates/playright-cli/tests/browser_chromium/phase6_acceptance.rs) |
| **v0.3.3 — Agent UX Field Hardening** | Raw frame twins, ref diagnostics, `wait <ms>`, secret redaction, Claude skill sync | [v0.3.3-agent-ux-field-hardening.md](docs/specs/v0.3.3-agent-ux-field-hardening.md) |
| **v0.3.4 — Playwright Parity** | Parity defects found by migrating Playwright's TodoMVC suite (24 / 24), `toMatchAriaSnapshot` | [v0.3.4-playwright-parity.md](docs/specs/v0.3.4-playwright-parity.md) |
| **v0.3.5 — Realistic Suite Parity** | `page.route` / `unrouteAll`, `page.clock`, `grantPermissions`, new matchers, measured against a realistic Playwright suite | [v0.3.5-playwright-parity-realistic-suite.md](docs/specs/v0.3.5-playwright-parity-realistic-suite.md) |
| **v0.3.14–v0.3.17 — Full Playwright Parity** | Native macOS 14+ WebKit proxy, `routeWebSocket`, HAR replay/recording, `use.video`, `use.trace` + `show-trace`, `JSHandle`/`ElementHandle`, `--ui`/`--debug`/`codegen`/`page.pause()`, `html`/`blob` reporters, 171/171 dual-engine suite | [CHANGELOG.md](CHANGELOG.md) |
| **v0.4.0 — AI-Native & Ecosystem** | Self-healing `playright fix`, 8-category flake diagnosis, 17-tool multi-session/multi-tab MCP server, `playright migrate --report`, official `action.yml`, static docs site & reproducible benchmarks | [CHANGELOG.md](CHANGELOG.md) |
| **v0.5.0 — Remote & Mobile Safari** | Authenticated remote TCP/SSH daemon (`--listen` / `--remote` / `daemon connect ssh://...`) and native macOS Xcode iOS Simulator Safari (`playright ios`, `--engine ios-safari`) | [CHANGELOG.md](CHANGELOG.md) |
| **v0.5.1 — Visual Review UI** | Local 4-mode visual snapshot approval studio (`playright review`: Side-by-Side, Swipe, Onion Skin, Diff, keyboard shortcuts `a`/`r`/`u`, atomic backups + undo, `--json` agent mode) | [CHANGELOG.md](CHANGELOG.md) |
| **v0.6.0 — Built-in Quality Gates** | Zero-dep dual-engine `toPassAccessibilityAudit()`, `toMeetPerformanceBudget()`, `toPassSecurityAudit()`, `--audit=a11y,perf,security` & `use.audit` | [v0.6.0-quality-gates.md](docs/specs/v0.6.0-quality-gates.md) |
| **v0.6.1 — Flake History, Quarantine & Watch** | Local `.playright/history.jsonl` flake scoring & commit blame (`playright flakes`), `--quarantine`, and instant watch-on-save (`playright test --watch`) | [v0.6.1-flakes-and-watch.md](docs/specs/v0.6.1-flakes-and-watch.md) |
| **v0.6.2 — Autonomous QA (`explore` & `generate`)** | Autonomous BFS bug hunter (`playright explore`) with JSON/HTML report + smoke spec emitter, and live-verified Test-from-a-Sentence (`playright generate`) | [v0.6.2-autonomous-qa.md](docs/specs/v0.6.2-autonomous-qa.md) |
| **v0.7.0 — Smart Test Selection & Mock Vault** | PR-diff smart test selection (`playright test --impacted [--base <ref>]` with 4-layer import/route `.playright/impact-map.json`), and deterministic 0ms Network Mock Vault (`playright test --mock=record\|replay\|auto`, `playright mock list\|inspect\|verify\|clean`) with canonical matching & auto secret redaction | [v0.7.0-impacted-and-mock-vault.md](docs/specs/v0.7.0-impacted-and-mock-vault.md) |

---

<p align="center">
  <strong>PlayRight</strong> — Because we do things Right.
</p>
