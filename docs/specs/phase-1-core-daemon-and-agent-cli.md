# Phase 1 Specification — Core Daemon, Shared Chromium & Agent-Native CLI (`v0.1`)

**Milestone Target**: Replace Playwright + Playwright MCP in daily AI coding agent sessions with a single static Rust binary (`playright`), reducing multi-agent memory consumption by **> 80%**, cutting navigation/action latency by **10x**, and delivering vision-first Context Capsules.

See [ARCHITECTURE.md](../../ARCHITECTURE.md) for wire framing, session isolation precedence, and the Hot/Cold hibernation state machine.

---

## 1. Scope & Deliverables

Phase 1 delivers:
1. **`playright` single static Rust binary** (`crates/playright-cli` + `crates/playright-daemon` + `crates/playright-cdp` + `crates/playright-vision` + `crates/playright-protocol` + `crates/playright-engine`).
2. **Background `playrightd` daemon** auto-spawned safely on first command with `flock` concurrency protection.
3. **Shared Chromium backend** communicating over raw OS pipe (`--remote-debugging-pipe`), with a pre-warmed context pool and Hot/Cold LRU tab hibernation.
4. **HMR-aware Smart Auto-Wait & Actionability Engine** eliminating arbitrary `waitForTimeout` hacks.
5. **Vision Pipeline & Set-of-Mark (SoM) Compositor** outputting compact annotated WebP frames (`@1..@N`) + resilient `@ref` mapping.
6. **Context Capsule & Telemetry Delta RingBuffer** surfacing console errors, uncaught exceptions, HTTP `>= 400` responses, and Next.js/Vite error overlays automatically.
7. **Action Batching (`playright do`)** and **Auth Profile Vault (`playright auth`)**.
8. **Built-in `playright mcp`** stdio bridge + agent **`skills/playright/SKILL.md`**.

---

## 2. Daemon Lifecycle & Process Supervision (`crates/playright-daemon`)

### 2.1 Zero-Race Auto-Spawn (`playright` CLI Bootstrap)

When 10 agents invoke `playright open` simultaneously on a cold machine:
1. Client attempts non-blocking `UnixStream::connect("~/.playright/playrightd.sock")`.
2. On `ConnectionRefused` or `NotFound`:
   - Client acquires an exclusive `flock(LOCK_EX)` on `~/.playright/playrightd.lock`.
   - Re-checks socket connection inside lock (in case a sibling process already booted `playrightd`).
   - If still down, unlinks stale socket, spawns `playright daemon --foreground=false` detached (`setsid`, stdout/stderr redirected to `~/.playright/playrightd.log`), and polls socket readiness with exponential backoff (`5 ms`, `10 ms`, `20 ms` up to `3000 ms`).
   - Releases lock and dispatches original command.

### 2.2 Daemon Supervision & Crash Recovery

- **Idle Shutdown**: Background watchdog exits cleanly after `daemon.idle_timeout_secs` (default `1800s`) only when active `HOT` + `FROZEN` + `COLD` session count is `0` (or `PLAYRIGHT_DAEMON_PERSIST=1` is unset and no commands arrived).
- **Browser Process Crash Recovery**:
  - `playrightd` monitors the Chromium child process exit status and CDP pipe EOF.
  - Whenever a tab transitions to `HOT`, `FROZEN`, or `COLD`, `playrightd` keeps its latest `HibernatedTabState` checkpoint updated in `~/.playright/hibernated/` on navigation/settle.
  - If Chromium unexpectedly crashes (`SIGSEGV`/`SIGKILL`), `playrightd` marks all live sessions `COLD`, restarts Chromium cleanly, replenishes the pre-warmed context, and transparently rehydrates sessions on their next command.

---

## 3. Shared Chromium Engine (`crates/playright-cdp`)

### 3.1 Raw `--remote-debugging-pipe` Transport

PlayRight does **not** bind an open localhost TCP debugging port (avoiding port collisions, localhost firewall noise, and WebSocket framing overhead):
- On macOS/Linux, `playrightd` creates two `pipe()` pairs prior to `exec` and maps them to child **FD 3 (Chromium read / daemon write)** and **FD 4 (Chromium write / daemon read)** before passing `--remote-debugging-pipe`.
- Messages are `\0`-terminated UTF-8 JSON-RPC 2.0 frames routed directly via a lock-free `tokio::mpsc` multiplexer indexed by `(sessionId, id)` for flattened CDP target sessions (`Target.setAutoAttach({ autoAttach: true, waitForDebuggerOnStart: false, flatten: true })`).

### 3.2 Browser Binary Discovery Order

1. `PLAYRIGHT_CHROME_PATH` environment variable (fail fast if set and invalid).
2. `config.toml` `[engines.chromium].binary_path` (if not `"auto"`).
3. Managed PlayRight browser: `~/.playright/browsers/chrome-headless-shell-*/chrome-headless-shell`.
4. System macOS / Linux installations in order:
   - `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`
   - `/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary`
   - `/Applications/Chromium.app/Contents/MacOS/Chromium`
   - `/Applications/Brave Browser.app/Contents/MacOS/Brave Browser`
   - Linux `PATH` lookup: `chrome-headless-shell`, `google-chrome`, `chromium`, `chromium-browser`.

### 3.3 Memory-Hardened Launch Arguments

```text
--remote-debugging-pipe
--headless=new                              # Full WebGL/CSS/GPU fidelity, or chrome-headless-shell binary
--user-data-dir=~/.playright/tmp-profile-<pid>
--no-first-run
--no-default-browser-check
--disable-sync
--disable-extensions
--disable-component-extensions-with-background-pages
--disable-default-apps
--disable-background-networking
--disable-background-timer-throttling       # Daemon controls freeze explicitly via Page.setWebLifecycleState
--disable-backgrounding-occluded-windows
--disable-renderer-backgrounding
--disable-breakpad
--disable-domain-reliability
--disable-ipc-flooding-protection
--metrics-recording-only
--mute-audio
--renderer-process-limit=6
--js-flags=--max-old-space-size=256
--force-gpu-mem-available-mb=256
--disable-features=Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,InterestFeedContentSuggestions,AutofillServerCommunication
```

### 3.4 Pre-Warmed Standby Pool

- Immediately upon CDP handshake completion, `playrightd` creates `prewarmed_contexts` (default `1`) blank `BrowserContext` + `Target.createTarget("about:blank")` and pre-injects PlayRight's lightweight runtime helper (`Page.addScriptToEvaluateOnNewDocument`).
- When `playright open` runs for a new session, it atomically pops the warm target in **< 1 ms**, attaches network/console CDP listeners, applies viewport/auth cookies, and begins navigation—while a background Tokio task creates the replacement warm context.

---

## 4. HMR-Aware Smart Auto-Wait & Actionability Engine

PlayRight distinguishes **Pre-Action Actionability** from **Post-Action Smart Settle**.

### 4.1 Pre-Action Actionability Checks

Before dispatching `Input.dispatchMouseEvent` or `Input.dispatchKeyEvent` for `click`, `fill`, `select`, `check`, or `hover`:

1. **Resolve Target**: Look up `@ref` in `RefMap` (see §5.2) or selector query.
2. **Attached & Visible**: Compute `DOM.getBoxModel` / `getBoundingClientRect()`. Width and height must both be `> 0`, `visibility !== 'hidden'`, and `opacity !== '0'` (configurable `--force` bypasses opacity/hit-test).
3. **Scroll Into View**: Invoke `scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' })` if outside viewport.
4. **Layout Stability Check**: Sample bounding rect across **2 consecutive `requestAnimationFrame` frames** (`delta_x < 0.5px && delta_y < 0.5px && delta_w < 0.5px && delta_h < 0.5px`). Wait up to `action_timeout_ms` if animating (e.g., slide-in drawer or GSAP entrance).
5. **Enabled State**: Reject `disabled` attributes or `aria-disabled="true"` with `ErrorCode::ElementDisabled`.
6. **Hit-Test Verification**: Evaluate `document.elementFromPoint(cx, cy)` at the chosen center point (fallback: 5-point sample grid across box if partially clipped). If another overlay/modal covers the element, return `ErrorCode::ElementObscured` identifying the covering element's tag/text/role so the agent sees *why* (e.g., `"Blocked by div[role=dialog] 'Cookie Consent'"`).

### 4.2 Post-Action Smart Settle Algorithm

Traditional `networkidle` hangs indefinitely on Next.js (`/_next/webpack-hmr`), Vite (`/@vite/client`), Clerk/Supabase WebSockets, or telemetry beacons. PlayRight tracks network + DOM quiescence natively inside `playrightd`:

1. **Ignored URL Filter (Glob/Regex Matcher)**:
   - Any `WebSocket` or `EventSource` connection is excluded from blocking settle.
   - Requests matching `config.settle.ignore_url_patterns` (HMR endpoints, analytics, Sentry, PostHog) are excluded.
2. **Active Request Tracking**:
   - Via CDP `Network.requestWillBeSent`, `Network.loadingFinished`, and `Network.loadingFailed`, `playrightd` tracks `in_flight_tracked_requests` initiated on the page.
   - Note: HTTP responses are still captured for the Telemetry Delta even if ignored for settle? *Correction*: ignored URLs skip settle blocking, while `4xx`/`5xx` API responses remain captured unless explicitly muted.
3. **DOM + Frame Quiescence Window**:
   - An in-page observer records `last_dom_mutation_ms` (`MutationObserver` on `document.documentElement` watching `childList`, `subtree`, `attributes`) and ensures at least **2 `requestAnimationFrame` commits** have occurred after any click/navigation.
4. **Completion Condition**:
   - **Settled** when `in_flight_tracked_requests == 0` AND `(now_ms - last_dom_mutation_ms) >= quiet_window_ms` (default `50 ms`) AND `raf_ticks >= 2`.
   - If `settle_timeout_ms` (default `5000 ms`) expires during exploratory CLI commands (`open`, `click`, `do`), PlayRight returns `Ok` with `settled: false` and a concise warning (`"Settle timeout: 1 pending request GET /api/stream"`) instead of throwing away the screenshot—giving the agent full visibility into loading spinners or hung requests. (`--strict-settle` turns timeout into `ErrorCode::SettleTimeout`).

---

## 5. Vision Pipeline & Set-of-Mark (SoM) Renderer (`crates/playright-vision`)

### 5.1 Single-Pass Interactive DOM Extraction

When `snap` runs (or after `--snap`), `playrightd` executes a single optimized in-page script returning a JSON array of candidate interactive elements:
- **Collected elements**: `a[href]`, `button`, `input`, `select`, `textarea`, `summary`, `[role="button" | "link" | "textbox" | "checkbox" | "radio" | "combobox" | "menuitem" | "tab" | "switch" | "option"]`, `[contenteditable="true"]`, `[tabindex]:not([tabindex="-1"])`, and clickable elements with `cursor: pointer` + non-empty direct text or `aria-label`.
- **Shadow DOM & Same-Origin Iframes**: Pierces open `shadowRoot` trees and traverses accessible child frames automatically, offsetting coordinates by each frame's viewport rect.
- **Extracted metadata per candidate**:
  - Viewport-clipped bounding box `(x, y, w, h)` in CSS pixels
  - Computed accessible `role` (or tag fallback) and accessible `name` (WAI-ARIA name computation: `aria-labelledby` $\rightarrow$ `aria-label` $\rightarrow$ `<label for>` $\rightarrow$ `alt`/`title`/`placeholder` $\rightarrow$ innerText truncated to 80 chars)
  - State flags: `disabled`, `checked` (`true`/`false`/`"mixed"`), `expanded`, `required`, `value_preview` (masked `••••` for `input[type="password"]`!)
  - Stable fallback semantic selector + CDP `backendNodeId` resolved in batch (`DOM.getNodeForLocation` or `Runtime.callFunctionOn` + `DOM.describeNode`).
- **Reading-Order Sort**: Candidates are sorted top-to-bottom (`floor(y / 12)` row buckets so elements on the same horizontal row sort cleanly left-to-right), capped at `vision.max_som_badges` (default `120`), and assigned IDs `@1`..`@N`.

### 5.2 Resilient `@ref` Resolution (`RefMap`)

Modern React/Next.js apps frequently re-render elements between snapshots. Each `@ref` stores a **4-tier resolution chain**:

```rust
pub struct RefTarget {
    pub ref_id: u32,                      // e.g. 3 for "@3"
    pub backend_node_id: Option<i64>,     // Primary exact node pointer
    pub frame_id: String,
    pub role: String,
    pub accessible_name: String,
    pub fallback_css: String,             // Compact unique CSS selector
    pub last_center: (f64, f64),          // Viewport coordinates at snap time
}
```

Resolution order on `playright click @3`:
1. Resolve `backend_node_id` via `DOM.resolveNode`. Verify element is still connected (`isConnected === true`).
2. If detached (React replaced the DOM node with identical semantics), query by `(role, accessible_name)` if unique, else `fallback_css`.
3. If the node moved moderately (`< 120px`), follow the node's *new* bounding box!
4. If none match, return `ErrorCode::StaleRef` with `near_matches` and refresh the `ContextCapsule` so the agent recovers in 1 step.

### 5.3 Native Rust SoM Compositor & WebP Encoding

1. Engine captures uncompressed RGBA frame (`Page.captureScreenshot({ format: "png" })` or raw bitmap decoded in Rust; optional `--full` captures full scroll height).
2. `crates/playright-vision` draws crisp high-contrast pill badges (`1`, `2`, `3`...) using an embedded sans-serif bitmap/TTF font (`inter-bold` / `jetbrains-mono` embedded via `include_bytes!`):
   - **Color coding by role** for instant visual scanning: Blue `#2563EB` (buttons/actions), Emerald `#059669` (inputs/forms), Amber `#D97706` (links/navigation), Violet `#7C3AED` (selects/toggles).
   - **Greedy Overlap Avoidance**: Each badge prefers `(x - 2, y - 14)`. If that collides with an already-placed badge rect, test 4 candidate corners `(top-left-outside, top-left-inside, top-right, bottom-left)` and clamp inside canvas bounds so small icon buttons remain readable.
3. Encode final RGBA buffer to **WebP** (`webp` crate, lossy quality `80`, or lossless `--lossless`) and write atomically to `~/.playright/cache/frames/<session_id>/<seq>.webp` (typical size: **35–90 KB** vs 800 KB–2 MB raw PNG).

---

## 6. Context Capsule & Telemetry Delta RingBuffer

### 6.1 Per-Session Telemetry RingBuffer

Every session maintains an in-memory bounded `VecDeque<TelemetryEvent>` (capacity `512` events) capturing:
- `ConsoleError` / `ConsoleWarn` (with normalized message + top 2 stack frames)
- `UncaughtPageError` (`Runtime.exceptionThrown`)
- `HttpFailure`: any response with `status >= 400`, capturing `method`, `url`, `status`, and the **first 512 bytes of response body** (`Network.getResponseBody` fetched asynchronously for JSON/text `4xx`/`5xx` responses!)
- `RequestFailed`: `net::ERR_CONNECTION_REFUSED`, DNS failure, CORS block
- `FrameworkErrorOverlay`: automatic lightweight check for Next.js (`nextjs-portal` shadow root / `#__next_error__`) or Vite (`vite-error-overlay`) active error banners, extracting file path, line number, and compiler message!

Each command tracks `last_delivered_seq`. Calling any command returns **only the Telemetry Delta since the previous command**—never spamming the agent with stale startup logs.

### 6.2 Context Capsule Format (Compact Agent Text + `--json`)

Default human/agent output is designed to consume **< 350–800 tokens total** while giving complete situational awareness:

```text
[playright] session=feat-checkout engine=chromium state=HOT (14ms)
URL: http://localhost:3000/checkout
Title: Checkout — Acme Store
Frame: /Users/antoine/.playright/cache/frames/feat-checkout/0014.webp (1280x800, 54 KB)

Interactive Refs (11 visible):
  @1  [link]     "Back to Cart"
  @2  [textbox]  "Email"                     value="antoine@karibew.dev"
  @3  [textbox]  "Promo code"                placeholder="SAVE20"
  @4  [button]   "Apply"
  @5  [checkbox] "Save payment method"       checked=false
  @6  [button]   "Pay $49.00"                disabled

Telemetry Delta (since last command):
  ! HTTP 422 POST /api/promo -> {"error":"Invalid or expired promo code"}
  ! console.error: Failed to validate coupon at PromoBox.tsx:48
```

Passing `--json` emits the strongly-typed `ContextCapsule` JSON matching the exact same fields for programmatic consumers.

---

## 7. Auth Profile Vault (`playright auth`)

Eliminates repeated login flows across 15 parallel sessions:
- **Storage**: `~/.playright/profiles/<name>.json` (`0600` owner-only permissions).
- **Schema**:
  ```rust
  pub struct AuthProfile {
      pub name: String,
      pub created_at_unix_ms: u64,
      pub origin_hint: String,
      pub cookies: Vec<CookieRecord>,
      pub origin_storage: Vec<OriginStorageSnapshot>, // localStorage + sessionStorage
  }
  ```
- **Commands**:
  - `playright auth save <name>` — Extracts all cookies (`Storage.getCookies`) and `localStorage`/`sessionStorage` from the current session's origins and writes `<name>.json`.
  - `playright auth use <name>` — Injects cookies and pre-document storage scripts into the current session.
  - `playright auth list` / `playright auth rm <name>` — Lists or deletes saved profiles.
  - Inline flag: `playright open <url> --as <name>` clones `<name>` into the fresh context prior to navigation in **< 5 ms**.

---

## 8. Complete CLI Command Surface, Action Batching & Built-in MCP

### 8.1 CLI Commands (`playright <subcommand> [flags]`)

Global flags on every command: `--session <id>`, `--json`, `--quiet`, `--timeout <ms>`, `--engine <chromium|webkit>` (Phase 3), `--strict-settle`.

| Command | Arguments & Flags | Description |
| :--- | :--- | :--- |
| `open` | `<url> [--as <profile>] [--viewport WxH] [--no-snap]` | Claim/rehydrate context, optionally load auth profile, navigate, smart-settle, return Context Capsule + SoM snap. |
| `snap` | `[--full] [--raw] [--cached] [--no-som] [--out <path>]` | Capture WebP screenshot + SoM badges + refresh `RefMap` + telemetry delta (`--cached` serves cold state without waking). |
| `click` | `<target> [--button left\|right\|middle] [--dbl] [--force] [--snap]` | Click `@ref` or text/CSS locator with full actionability & hit-test check. |
| `fill` | `<target> <value> [--clear] [--snap]` | Focus, clear (unless `--clear=false`), fill input/textarea with synthetic `input` + `change` events (React/Vue controlled-input safe). |
| `type` | `<target> <text> [--delay <ms>] [--snap]` | Key-by-key typing (`keyDown`/`char`/`keyUp`) for autocomplete/command palettes. |
| `press` | `<key> [--target <ref>] [--snap]` | Press shortcut or key (e.g., `Enter`, `Escape`, `Meta+k`, `Shift+Tab`). |
| `select` | `<target> <value_or_label> [--snap]` | Select option on native `<select>` by value or visible label. |
| `check` / `uncheck` | `<target> [--snap]` | Idempotently set checkbox/switch state. |
| `hover` | `<target> [--snap]` | Move pointer to element center, trigger hover menus/tooltips. |
| `scroll` | `[--dir down\|up\|left\|right] [--px <n>] [--to <target>] [--snap]` | Smooth/instant viewport or container scroll. |
| `upload` | `<target> <file_path...>` | Attach local file(s) to `<input type="file">` via `DOM.setFileInputFiles`. |
| `wait` | `[--text <str>] [--url <glob>] [--selector <sel>] [--ms <n>]` | Explicit wait for dynamic text, route transition, or element visibility. |
| `eval` | `<js_expression>` | Execute async JS inside page context (`await` supported) and return JSON result. |
| `back` / `forward` / `reload` | `[--snap]` | History navigation with smart settle. |
| `do` | `'<step1>' '<step2>' ... [--snap]` | Execute multiple actions sequentially inside `playrightd` in **1 IPC round-trip**. |
| `auth` | `save <name> \| use <name> \| list \| rm <name>` | Manage local authentication profile snapshots. |
| `console` / `network` | `[--errors] [--clear] [--limit <n>]` | Inspect full buffered console or network logs (`--errors` filters `>=400` / exceptions). |
| `sessions` | `list \| close [<id>\|--all] \| pin \| unpin` | Inspect live/frozen/cold sessions, RAM usage, pin or close contexts. |
| `status` | `[--json]` | Show `playrightd` PID, uptime, Chromium PID, total RSS, active `HOT`/`FROZEN`/`COLD` tab counts. |
| `daemon` | `start \| stop \| restart \| logs` | Explicit daemon lifecycle management. |
| `mcp` | `[--stdio]` | Expose PlayRight tools (`open`, `snap`, `do`, `click`, `fill`, `eval`, `console`, `sessions`) over MCP stdio inside the same Rust binary. |

### 8.2 Action Batching (`playright do`) Grammar & Semantics

Example:
```bash
playright do \
  'open http://localhost:3000/login' \
  'fill @1 "antoine@karibew.dev"' \
  'fill @2 "supersecret"' \
  'click @3' \
  'wait --url "**/dashboard"' \
  --snap
```

Execution rules inside `playrightd`:
- **Supported step verbs**: `open`, `click`, `dblclick`, `fill`, `type`, `press`, `select`, `check`, `uncheck`, `hover`, `scroll`, `wait`, `auth use`, `eval`.
- **Tokenization**: Shell-like single/double quote tokenizer implemented cleanly in `playright-protocol` (`shell_words` rules).
- **Intra-Batch Ref Refresh**: If an earlier step inside `do` navigates or triggers DOM updates, subsequent `@ref` lookups still run against the latest DOM snapshot if referenced via semantic selector, or `playrightd` refreshes `RefMap` automatically whenever URL changes mid-batch before resolving `@N`!
- **Atomic Failure Reporting**: On failure at step `i`, execution stops immediately, captures an annotated failure screenshot, sets `failed_step_index: Some(i)`, appends `near_matches` + `telemetry_delta`, and returns `ErrorCode::BatchStepFailed` so the agent fixes the exact broken step in 1 turn.

### 8.3 Agent Skill (`skills/playright/SKILL.md`)

Shipped in `skills/playright/SKILL.md` so any coding agent (Claude Code, Codex, Antigravity, Cursor) knows the exact fast-path pattern:
1. Always prefer `playright open <url> --as <role>` when an auth profile exists.
2. Always batch multi-field forms via `playright do '...' --snap` instead of calling `fill` 4 times.
3. Read the **Telemetry Delta** before guessing why a UI click did not transition—HTTP 500 bodies and React/Next error overlays are printed automatically.
4. Inspect the saved `.webp` frame path with the agent's vision/read tool whenever layout, styling, spacing, or visual QA matters.
5. Pass `--session <worktree-or-task>` only when intentionally sharing or separating sub-sessions; otherwise rely on automatic TTY/agent isolation.

---

## 9. Phase 1 Acceptance Criteria & Benchmark Suite

Phase 1 is complete only when all automated checks and benchmarks pass on macOS Apple Silicon:

1. **15-Session Memory Stress Test**: Launch 15 distinct `--session` instances against a Next.js + Tailwind dashboard app (`max_hot_tabs = 4`, `freeze_after_secs = 5`, `hibernate_after_secs = 15`). Capture 1 `snap` in each session, wait 20s, verify total RSS across `playrightd` + Chromium process tree is **< 650 MB** and re-opening session #1 seamlessly restores URL, cookies, `localStorage`, and scroll position.
2. **Pre-Warmed Open Latency**: `p95` overhead of `playright open http://127.0.0.1:<port>/empty.html` (after daemon warm-up) **< 35 ms** excluding network response.
3. **Batched Login Latency**: 4-step login (`fill`, `fill`, `click`, `wait --url`) + final `--snap` executes in **< 400 ms** on localhost.
4. **HMR Settle Correctness**: Against a live Next.js dev server with an open `/_next/webpack-hmr` WebSocket and active polling analytics stub, `playright open` and `playright click` settle in **< 250 ms** instead of hanging until timeout.
5. **React Re-Render `@ref` Resilience**: Mutate/remount an identical React button component between `snap` and `click @ref`; verify 4-tier `RefMap` fallback locates and clicks the button without `StaleRef`.
6. **Concurrent Cold-Boot Safety**: Spawn 10 parallel `playright open` subprocesses simultaneously with no daemon running; verify `flock` guarantees exactly **1** `playrightd` PID and **1** Chromium PID, with all 10 commands succeeding cleanly.
