<p align="center">
  <img src="./docs/assets/hero-banner.svg" alt="PlayRight — Because we do things Right. Agent-native browser runtime and zero-cold-start E2E test runner." width="100%" />
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust_Core-playrightd-10B981?style=flat-square&labelColor=090D16" alt="Rust Core playrightd" />
  <img src="https://img.shields.io/badge/Swift_6-WKWebView_%2B_Metal-8B5CF6?style=flat-square&labelColor=090D16" alt="Swift 6 WKWebView + Metal" />
  <img src="https://img.shields.io/badge/Drop--in-%40playright%2Ftest-3B82F6?style=flat-square&labelColor=090D16" alt="@playright/test Drop-in" />
  <img src="https://img.shields.io/badge/Agent--Native-CLI_%26_MCP-F59E0B?style=flat-square&labelColor=090D16" alt="Agent-Native CLI and MCP" />
  <img src="https://img.shields.io/badge/Platform-macOS_%2B_Linux-334155?style=flat-square&labelColor=090D16" alt="macOS and Linux" />
</p>

<p align="center">
  <a href="#why-playright">Why PlayRight</a> &nbsp;·&nbsp;
  <a href="#benchmarks--comparison">Benchmarks</a> &nbsp;·&nbsp;
  <a href="#six-unfair-advantages">6 Unfair Advantages</a> &nbsp;·&nbsp;
  <a href="#quickstart">Quickstart</a> &nbsp;·&nbsp;
  <a href="#cli-cheat-sheet">CLI Cheat Sheet</a> &nbsp;·&nbsp;
  <a href="#mcp--agent-skill">MCP &amp; Skill</a> &nbsp;·&nbsp;
  <a href="#architecture--specs">Architecture &amp; Specs</a>
</p>

---

**PlayRight** is a single-daemon, memory-budgeted browser runtime and zero-cold-start TypeScript E2E test runner built for AI coding agents and fast local/CI test suites. It replaces 15 redundant Node + Chromium process trees with one static Rust control plane (`playrightd`), vision-first Set-of-Mark Context Capsules, and a dual-engine backend pairing shared Chromium with zero-download macOS `WKWebView` + Metal.

<a id="why-playright"></a>

## Playwright wasn't built for 15 AI agents sharing your Mac

Playwright was designed for isolated, human-authored test scripts. The moment you run 10–20 parallel AI coding agents, worktrees, or subagents on one machine, three structural taxes compound fast:

1. **The Memory Tax** — Every Playwright or Playwright MCP session spawns its own Node.js driver and its own independent Chromium process tree (`Browser` + `GPU` + `Network` + `Utility` + `Renderer`). Across 15 concurrent agents, that locks **~6–10 GB of RAM** (~7,800 MB typical)—even though agents spend ~90% of wall-clock time waiting on LLM inference while idle renderers sit pinned in memory.
2. **The Token & Turn Tax** — Dumping raw accessibility trees or HTML burns **20,000–40,000+ tokens** per step, while plain screenshots leave agents guessing pixel coordinates. Worse, filling a 4-field form through single-action MCP tools costs **5 consecutive LLM round-trips** before submitting.
3. **The HMR & Cold-Start Tax** — Standard `networkidle` waits hang indefinitely on Next.js (`/_next/webpack-hmr`), Vite (`/@vite/client`), and Supabase/Clerk WebSockets—pushing teams into brittle `waitForTimeout(2000)` hacks. Meanwhile, every `npx playwright test` run burns **~2–6 seconds** cold-booting TypeScript transpilers, Node workers, and fresh browsers before line 1 executes.

PlayRight moves session lifecycle, tab hibernation, Set-of-Mark rendering, smart settle, and locator waits into a single shared Rust daemon (`playrightd`) listening on `~/.playright/playrightd.sock`.

<a id="benchmarks--comparison"></a>

## Benchmarks & Side-by-Side Comparison

<p align="center">
  <img src="./docs/assets/ram-benchmark.svg" alt="PlayRight vs Playwright benchmark: under 580 MB vs ~7,800 MB for 15 concurrent sessions, and under 50 ms vs ~3,800 ms cold-start test runner latency." width="100%" />
</p>

> *Target system budgets from [ARCHITECTURE.md](ARCHITECTURE.md) and the Phase 1–3 specifications, baselined on macOS Apple Silicon (15 concurrent sessions with `max_hot_tabs = 4`, `freeze_after_secs = 10`, `hibernate_after_secs = 60`).*

| Capability | Playwright + Node MCP | PlayRight |
| :--- | :--- | :--- |
| **Process Model** | *N* Node servers + *N* full browser trees | **1** Rust daemon (`playrightd`) + shared engine contexts |
| **RAM (15 parallel sessions)** | ~7,800 MB (~6–10 GB) | **< 580 MB target** (< 650 MB hard cap via LRU Hot/Cold pool) |
| **Session Open Latency** | ~2,000–5,000 ms cold boot | **< 20 ms** (pre-warmed standby context pool) |
| **Agent Vision & Context** | ~40k-token raw DOM or plain PNG | **Context Capsule (~300–800 tokens)**: WebP Set-of-Mark (`@1..@N`) + refs + deltas |
| **Multi-Step Forms** | 1 LLM turn per click/fill | **1-Turn Batching** (`playright do '...' --snap` over 1 IPC round-trip) |
| **Dev Server / HMR** | `networkidle` hangs on HMR sockets | **HMR-Aware Smart Settle** (ignores HMR/SSE/analytics + 50 ms DOM quiet window) |
| **Auth State Reuse** | Repeat login flows or manual JSON wiring | **Auth Vault** (`--as admin` clones cookies + storage in **< 5 ms**) |
| **E2E Test Runner Boot** | ~3,800 ms cold boot (`npx playwright test`) | **< 50 ms** (`playright test` leases warm contexts over UDS) |
| **Visual Regression** | Node `pixelmatch` / external deps | **Native Rust YIQ Perceptual Diff** + anti-aliasing filter (**< 15 ms**) |
| **Browser Engines** | ~1.2 GB downloaded browser binaries | **Dual-Engine**: shared Chromium + zero-download macOS `WKWebView`/Metal |

<a id="six-unfair-advantages"></a>

## 6 Unfair Advantages

### 1. Vision-First Context Capsules & Set-of-Mark (`@1..@N`)

<p align="center">
  <img src="./docs/assets/som-capsule.svg" alt="Split panel showing Set-of-Mark annotated dark checkout UI on the left and a ~300-token Context Capsule with @1..@6 refs and HTTP 422 telemetry delta on the right." width="100%" />
</p>

Instead of dumping megabytes of DOM noise, `playrightd` performs a single-pass interactive extraction (piercing open `shadowRoot` trees and same-origin iframes, automatically masking `input[type="password"]` values as `••••`) and composites crisp role-colored Set-of-Mark badges in pure Rust (`crates/playright-vision`) using greedy overlap avoidance:

- **Role color coding**: Blue `#2563EB` (buttons), Emerald `#059669` (inputs), Amber `#D97706` (links), Violet `#7C3AED` (selects/checkboxes) — encoded into **35–90 KB WebP** frames in **< 45 ms**.
- **Automatic Telemetry Delta RingBuffer**: Every command returns *only* the new `console.error`, uncaught exceptions, HTTP `>= 400` responses (with the **first 512 bytes of response body**), and active Next.js/Vite compiler overlays emitted since your last command.
- **4-Tier React Re-Render `@ref` Resilience**: Modern frameworks remount DOM nodes between snapshots. On `playright click @3`, `RefMap` resolves in order:
  1. Exact CDP `backendNodeId` (`DOM.resolveNode` + `isConnected`)
  2. Unique `(role, accessible_name)` semantic match
  3. Compact `fallback_css` selector
  4. Motion tracking (`< 120px` layout shift) — or structured `ErrorCode::StaleRef` with top 3 `near_matches` and a refreshed capsule.

---

### 2. 1-Turn Action Batching (`playright do`)

Multi-step interactions execute inside `playrightd` in **one IPC round-trip**, refreshing `RefMap` automatically mid-batch whenever a step navigates. If step `i` fails, execution halts immediately and returns `failed_step_index`, `near_matches`, `telemetry_delta`, and an annotated failure WebP.

```bash
# BEFORE: 5 slow LLM + MCP round-trips (~22s wall time across model turns)
#   Turn 1: navigate("/login") -> Turn 2: fill(email) -> Turn 3: fill(pass) -> Turn 4: click(Sign in) -> Turn 5: waitForURL

# AFTER: 1 LLM turn, 1 IPC round-trip (~180-400 ms on localhost)
playright do \
  'open http://localhost:3000/login' \
  'fill @1 "antoine@karibew.dev"' \
  'fill @2 "supersecret"' \
  'click @3' \
  'wait --url "**/dashboard"' \
  --snap
```

---

### 3. Hot / Frozen / Cold Tab Hibernation

PlayRight bounds total browser memory even when 15+ worktree agents keep sessions open all day:

```text
                  claim_prewarmed()
  [PREWARMED] ────────────────────────► [HOT]
  (~12-18 MB)                           (live DOM/GPU, 80-250 MB)
                                           │         ▲
               idle > 10s                  ▼         │ any command (~5 ms)
                                        [FROZEN] ────┘
                                        (timers/RAF paused, ~0% CPU)
                                           │
               LRU > max_hot_tabs (4) OR   │
               idle > 60s OR               ▼         rehydrate() (~80-150 ms)
               macOS MemoryPressure     [COLD] ──────────────────────────────► [HOT]
                                        (~50 KB in RAM; cookies, storage,
                                         scroll & form drafts on disk)
```

- **macOS Kernel Memory-Pressure Aware**: Subscribes to `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`. On `WARN`, `max_hot_tabs` shrinks to `max(2, cap / 2)`; on `CRITICAL`, active renderers compress to `1`.
- **Zero-Wake Cached Reads**: `playright snap --cached` serves a `COLD` session's last `ContextCapsule` + `.webp` frame in **< 2 ms** without booting a renderer.
- **Pinning & Test Leases**: `playright pin` locks critical tabs against eviction; `@playright/test` leases are automatically pinned for the duration of each test.

---

### 4. HMR-Aware Smart Settle & Instant Auth Vault (`--as admin`)

Never write `waitForTimeout(2000)` again. PlayRight separates **Pre-Action Actionability** (scroll, 2-frame `requestAnimationFrame` layout stability `< 0.5px`, enabled check, and 5-point hit-test that reports the exact obscuring overlay like `"Blocked by div[role=dialog] 'Cookie Consent'"`) from **Post-Action Smart Settle**:

- Ignores `WebSocket`, `EventSource`, Next.js/Vite HMR (`/_next/webpack-hmr*`, `/@vite/client*`, `/__vite_ping*`, `sockjs-node`), and analytics/Sentry beacons (`PostHog`, `Sentry`, `Google Analytics`) so dev servers settle in **~50 ms** instead of hanging until timeout.
- **Auth Profile Vault (`~/.playright/profiles/<name>.json`, `0600`)**: Capture `HttpOnly`/`Secure` cookies plus `localStorage`/`sessionStorage` once, then clone into any isolated session in **< 5 ms**:

```bash
# Authenticate once and save encrypted/owner-only profile snapshot
playright auth save admin

# Spawn a clean, isolated session already signed in as admin in < 5 ms
playright open http://localhost:3000/admin/billing --as admin
```

---

### 5. Zero-Cold-Start `@playright/test` + `playright export-test`

`@playright/test` mirrors ~95%+ of the Playwright Test API (`test`, `expect`, `Locator`, `page.route`, `test.use`, projects) while moving locator AST evaluation (`LocatorChain`) and `MutationObserver` assertion retries **into `playrightd`**—replacing Node polling storms with a single IPC call.

```ts
import { test, expect } from '@playright/test';

test.use({ as: 'customer' });

test('applies promo code and verifies layout', async ({ page }) => {
  await page.goto('/checkout');
  await page.getByLabel('Promo code').fill('SAVE20');
  await page.getByRole('button', { name: 'Apply' }).click();

  await expect(page.getByTestId('order-total')).toHaveText('Total: $39.00');
  await expect(page).toMatchScreenshot('checkout-discounted', {
    mask: [page.getByTestId('session-timestamp')],
  });
});
```

When a test fails under `--reporter=agent` (auto-enabled inside agent sessions), PlayRight prints an **Agent Failure Capsule** so the agent fixes the bug in one turn without adding `console.log` probes:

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
    Failure Snapshot (SoM): test-results/checkout-applies-promo-code/failure-som.webp

  Telemetry Window (last 5 events before failure):
    [network] HTTP 422 POST http://localhost:3000/api/promo -> {"error":"COUPON_EXPIRED"}
    [console.error] CouponService.ts:31 Uncaught CouponError: COUPON_EXPIRED
```

- **Native Rust Visual Diffing (`toMatchScreenshot`)**: Kotsarenko & Ramos YIQ perceptual pixel diff with subpixel anti-aliasing filtering in **< 15 ms**, outputting `expected.webp`, `actual.webp`, and `diff.webp`.
- **Exploratory Session to Permanent Test**: Turn any interactive agent session into a clean `.spec.ts` file (deduplicating redundant fills, dropping misclicks, lifting `test.use({ as })`, and auto-inserting web-first `toHaveURL` / `toBeVisible` assertions):

```bash
playright export-test tests/checkout.spec.ts --name "completes checkout"
playright test tests/checkout.spec.ts
```

---

### 6. Dual-Engine: Shared Chromium + Zero-Download macOS `WKWebView` / Metal

Playwright ships a ~350–450 MB custom WebKit build. On macOS, PlayRight plugs a `< 5 MB` Swift 6 helper (`playright-webkit`) into the `BrowserEngine` trait, reusing system **`WebKit.framework`**, **JavaScriptCore**, and **Metal** already resident in the `dyld` shared cache:

- **Zero Dock / Zero Focus Stealing**: Runs via `NSApplication.setActivationPolicy(.prohibited)` with offscreen buffered `NSWindow` hosts so Safari layout, Retina `2.0x` fonts, and `requestAnimationFrame` work without interrupting your terminal or editor.
- **POSIX Shared Memory Ring (`shm_open` + `mmap`)**: `WKWebView.takeSnapshot` composites on Metal and writes raw RGBA straight to a 4-slot 16 MB shared-memory ring—Rust encodes SoM + WebP in **< 35 ms** with zero PNG/Base64 intermediate hops.
- **Real `isTrusted === true` Native Input**: Synthesizes AppKit `NSEvent` mouse/keyboard events and intercepts `<input type="file">` via `WKUIDelegate` (no Finder modal), working cleanly with Radix UI, React 19 controlled inputs, and CSS `:hover` menus.

```bash
# Open the exact URL + auth state in Chromium and macOS WebKit concurrently
playright open http://localhost:3000/pricing --as pro --engine both

# Run perceptual cross-engine visual diff + bounding-box layout drift check
playright diff-engines --session pricing-audit
```

<a id="quickstart"></a>

## Quickstart

> **Project Status**: PlayRight is currently in active build-out from its finalized workspace architecture ([ARCHITECTURE.md](ARCHITECTURE.md)) and Phase 1–3 specifications ([`Cargo.toml`](Cargo.toml)). The commands below reflect the specified CLI and SDK interfaces across Phases 1–3.

### Build Workspace

```bash
git clone https://github.com/karibew/PlayRight.git
cd PlayRight
cargo build --release
```

### Interactive Agent Workflow (Phase 1)

```bash
# 1. Auto-starts playrightd (flock-safe), claims a pre-warmed context (< 20 ms), settles past HMR
playright open http://localhost:3000/login

# 2. Batch login in 1 turn and inspect the resulting Context Capsule + SoM WebP frame
playright do \
  'fill @1 "admin@acme.dev"' \
  'fill @2 "password123"' \
  'click @3' \
  'wait --url "**/dashboard"' \
  --snap

# 3. Save authenticated state once; reuse across 15 parallel sessions in < 5 ms
playright auth save admin
playright open http://localhost:3000/settings --as admin --session feat-billing
```

### Zero-Cold-Start Test Suite & Cross-Engine Verification (Phases 2–3)

```bash
# Export your exploratory session directly into a clean Playwright-compatible test
playright export-test tests/billing.spec.ts --session feat-billing --name "updates billing"

# Execute on the warm playrightd daemon (< 50 ms startup)
playright test tests/billing.spec.ts --workers=4

# Compare Chromium vs native macOS WKWebView/Metal rendering in one command
playright diff-engines --session feat-billing --threshold 0.15
```

<a id="cli-cheat-sheet"></a>

## Complete CLI Cheat Sheet

Global flags on every command: `--session <id>` · `--json` · `--quiet` · `--timeout <ms>` · `--engine <chromium|webkit|both>` · `--strict-settle`

| Command | Arguments & Key Flags | Purpose |
| :--- | :--- | :--- |
| `open` | `<url> [--as <profile>] [--viewport WxH] [--no-snap]` | Claim/rehydrate isolated context, load auth profile, navigate, smart-settle, snap |
| `snap` | `[--full] [--raw] [--cached] [--no-som] [--out <path>]` | Capture SoM WebP frame + refresh `@1..@N` `RefMap` (`--cached` skips waking `COLD` tabs) |
| `click` | `<target> [--button left\|right\|middle] [--dbl] [--force] [--snap]` | Click `@ref` or locator with 6-step actionability & hit-test verification |
| `fill` | `<target> <value> [--clear] [--snap]` | Clear and fill controlled inputs (`input` + `change` safe for React/Vue) |
| `type` | `<target> <text> [--delay <ms>] [--snap]` | Key-by-key typing (`keyDown`/`char`/`keyUp`) for command palettes & autocomplete |
| `press` | `<key> [--target <ref>] [--snap]` | Dispatch key chords (`Enter`, `Escape`, `Meta+k`, `Shift+Tab`) |
| `select` | `<target> <value_or_label> [--snap]` | Select `<option>` by value or visible label |
| `check` / `uncheck` | `<target> [--snap]` | Idempotently toggle checkbox or switch state |
| `hover` | `<target> [--snap]` | Move pointer to element center to trigger hover menus and tooltips |
| `scroll` | `[--dir down\|up\|left\|right] [--px <n>] [--to <target>] [--snap]` | Scroll viewport or nearest scrollable container |
| `upload` | `<target> <file_path...>` | Attach local files directly to `<input type="file">` without OS file dialogs |
| `wait` | `[--text <str>] [--url <glob>] [--selector <sel>] [--ms <n>]` | Wait explicitly for dynamic text, route transitions, or selector visibility |
| `eval` | `<js_expression>` | Evaluate async JS in page context (`await` supported) and return JSON |
| `back` / `forward` / `reload` | `[--snap]` | History navigation with HMR-aware Smart Settle |
| `do` | `'<step1>' '<step2>' ... [--snap]` | Execute batched steps sequentially in 1 IPC round-trip |
| `auth` | `save <name> \| use <name> \| list \| rm <name>` | Snapshot, inspect, inject, or delete local auth profiles (`0600`) |
| `console` / `network` | `[--errors] [--clear] [--limit <n>]` | Query full buffered console or network logs (`--errors` filters `>= 400` / exceptions) |
| `sessions` | `list \| close [<id>\|--all] \| pin \| unpin` | Inspect session states (`HOT`/`FROZEN`/`COLD`), RSS footprint, pin or close contexts |
| `status` | `[--json]` | Inspect `playrightd` PID, uptime, engine PIDs, total RSS, and active tab counts |
| `daemon` | `start \| stop \| restart \| logs` | Explicit daemon supervision and log tailing |
| `test` | `[paths...] [--workers <n>] [--grep <re>] [--reporter <mode>] [-u]` | Run `@playright/test` `.spec.ts` suites against warm `playrightd` contexts |
| `export-test` | `<out.spec.ts> [--session <id>] [--name <title>] [--assertions]` | Compile exploratory `ActionLog` steps into clean TypeScript E2E specs |
| `record` | `<url> -o <out.spec.ts>` | Interactive headful browser recording straight into `@playright/test` specs |
| `diff-engines` | `[--session <id>] [--threshold <f>]` | Run Chromium vs macOS `WKWebView` visual + bounding-box parity diff |
| `mcp` | `[--stdio]` | Start built-in MCP stdio server inside the same `playright` binary |

### Session Isolation Precedence

Every agent terminal or subagent gets strict cookie/storage/`@ref` isolation automatically without passing `--session`:

`--session <id>` &nbsp;→&nbsp; `PLAYRIGHT_SESSION` &nbsp;→&nbsp; `AGENT_SESSION_ID` / `CLAUDE_SESSION_ID` / `CODEX_THREAD_ID` &nbsp;→&nbsp; `SHA-256(tty, shell_pid, shell_start_time)` (`tty-<12hex>`) &nbsp;→&nbsp; `"default"`

<a id="mcp--agent-skill"></a>

## Built-in `playright mcp` & Agent Skill (`skills/playright/SKILL.md`)

When an MCP host requires tool schemas instead of shell execution, the same `playright` static binary exposes an embedded stdio MCP server (`open`, `snap`, `do`, `click`, `fill`, `eval`, `console`, `sessions`):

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

For CLI-capable coding agents (Claude Code, Codex, Antigravity, Cursor), PlayRight pairs with `skills/playright/SKILL.md` encoding the zero-waste workflow:
1. Reuse saved credentials via `playright open <url> --as <role>` before touching login screens.
2. Collapse multi-field interactions into `playright do '...' --snap` instead of burning one turn per field.
3. Read the **Telemetry Delta** first when a click stalls—HTTP `4xx`/`5xx` JSON bodies and Next.js/Vite error overlays are already extracted.
4. Inspect the saved `.webp` frame path when checking layout, spacing, or visual regressions.

<a id="architecture--specs"></a>

## Architecture & Deep-Dive Specifications

### System Topology

```text
+-----------------------------------------------------------------------------+
|                              CLIENT LAYER                                   |
|  1. `playright` CLI (`crates/playright-cli`)     -> MsgPack over UDS        |
|  2. `playright mcp` stdio bridge (in same bin)   -> MsgPack over UDS        |
|  3. `@playright/test` workers (`packages/test`)  -> JSON over UDS           |
+--------------------------------------+--------------------------------------+
                                       | ~/.playright/playrightd.sock (0600)
                                       v
+-----------------------------------------------------------------------------+
|                          DAEMON LAYER (`playrightd`)                        |
|  crates/playright-daemon                                                    |
|  +------------------------+  +---------------------+  +------------------+  |
|  | Session & Isolation    |  | Hot/Cold Tab Pool   |  | Telemetry Buffer |  |
|  | Resolver & Lease Mgr   |  | Freeze & Rehydrator |  | & Error Extractor|  |
|  +------------------------+  +---------------------+  +------------------+  |
|  +------------------------+  +---------------------+  +------------------+  |
|  | Smart Settle &         |  | Action Batcher &    |  | Auth Profile     |  |
|  | Actionability Engine   |  | E2E Action Recorder |  | Vault Manager    |  |
|  +------------------------+  +---------------------+  +------------------+  |
|  +-----------------------------------------------------------------------+  |
|  | Vision Subsystem (`crates/playright-vision`)                          |  |
|  | SoM Badge Compositor | WebP Encoder | YIQ Perceptual Diff Engine      |  |
|  +-----------------------------------------------------------------------+  |
+--------------------------------------+--------------------------------------+
                                       | `BrowserEngine` Trait (`crates/playright-engine`)
              +------------------------+------------------------+
              |                                                 |
              v                                                 v
+------------------------------------+      +------------------------------------+
| ChromiumCdpEngine                  |      | WebKitNativeEngine (Phase 3)       |
| (`crates/playright-cdp`)           |      | (`swift/playright-webkit`)         |
| - `--remote-debugging-pipe` FD 3/4 |      | - Headless `NSApplication` helper  |
| - Multi `BrowserContext` isolation |      | - `WKWebsiteDataStore.nonPersistent|
| - Pre-warmed standby context pool  |      | - Metal snapshot + POSIX shm ring  |
+------------------------------------+      +------------------------------------+
```

### Monorepo Structure

```text
PlayRight/
├── Cargo.toml                  # Rust workspace manifest
├── ARCHITECTURE.md             # Master system architecture & wire/memory contracts
├── README.md
├── crates/
│   ├── playright-protocol/     # IPC frames, command/response schemas, ErrorCode enum
│   ├── playright-engine/       # BrowserEngine async trait & canonical engine types
│   ├── playright-cdp/          # Zero-port FD 3/4 CDP pipe transport & Chromium supervisor
│   ├── playright-vision/       # Set-of-Mark compositor, WebP encoding, YIQ pixel diff
│   ├── playright-daemon/       # `playrightd`: session manager, hibernator, settle, telemetry
│   └── playright-cli/          # `playright` static binary (CLI, test coordinator, MCP stdio)
├── swift/
│   └── playright-webkit/       # Swift 6 helper: offscreen WKWebView + Metal + POSIX shm IPC
├── packages/
│   └── test/                   # `@playright/test` TypeScript SDK, locators, assertions, reporters
├── skills/
│   └── playright/              # Agent `SKILL.md` for CLI + vision workflows
└── docs/
    ├── assets/                 # Bespoke SVG architecture & benchmark visuals
    └── specs/
        ├── phase-1-core-daemon-and-agent-cli.md
        ├── phase-2-e2e-test-runner-and-recorder.md
        └── phase-3-webkit-native-dual-engine.md
```

<a id="roadmap"></a>

### Roadmap & Specification Index

| Phase | Milestone | Scope & Acceptance Targets | Specification |
| :--- | :--- | :--- | :--- |
| **Core** | Architecture | Wire protocol (`'M'`/`'J'`), session resolution precedence, Hot/Frozen/Cold state machine, `config.toml` schema | [ARCHITECTURE.md](ARCHITECTURE.md) |
| **Phase 1 (`v0.1`)** | Core Daemon, Shared Chromium & Agent CLI | `playrightd` `flock` auto-spawn, FD 3/4 CDP pipe, HMR smart settle, SoM WebP capsules, `playright do`, Auth Vault, `playright mcp` (`< 650 MB` @ 15 sessions, `< 35 ms` p95 warm open) | [phase-1-core-daemon-and-agent-cli.md](docs/specs/phase-1-core-daemon-and-agent-cli.md) |
| **Phase 2 (`v0.2`)** | `@playright/test` Runner & Recorder | Drop-in TS SDK (`< 50 ms` startup), engine-side `MutationObserver` waits, native Rust YIQ `toMatchScreenshot`, Agent Failure Capsules, `playright export-test` & `record` | [phase-2-e2e-test-runner-and-recorder.md](docs/specs/phase-2-e2e-test-runner-and-recorder.md) |
| **Phase 3 (`v0.3`)** | macOS Native `WKWebView` Dual-Engine | `BrowserEngine` trait, `< 5 MB` Swift 6 `playright-webkit`, Metal `takeSnapshot` over POSIX `shm_open`, `isTrusted` `NSEvent` synthesis, `--engine both` & `playright diff-engines` | [phase-3-webkit-native-dual-engine.md](docs/specs/phase-3-webkit-native-dual-engine.md) |
