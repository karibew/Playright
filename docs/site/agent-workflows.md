---
title: Agent Workflows
description: Agent-native browser automation with playright do batching, @N Set-of-Mark refs, Auth Vault, Failure Capsules, playright top, watch, record, MCP, and SKILL.md.
navOrder: 6
---

# Agent-Native Workflows

PlayRight is built from the ground up for AI coding agents (Claude Code, Codex, Cursor, Windsurf, Antigravity) running across parallel worktrees and subagents.

## Automatic Multi-Agent Session Isolation

Every shell, IDE agent, or subagent automatically receives an isolated browser context (separate cookies, `localStorage`, `sessionStorage`, IndexedDB, and `@ref` table) with zero manual flags. Session IDs resolve in strict priority order:

```text
--session <id>
  → PLAYRIGHT_SESSION
  → AGENT_SESSION_ID / CLAUDE_SESSION_ID / CODEX_THREAD_ID
  → SHA-256(tty, terminal session id)  (e.g. tty-a4f9c201e83b)
  → "default"
```

## 1-Turn Action Batching (`playright do`)

Instead of spending 5 LLM inference turns filling out a form one field at a time, batch an entire flow inside `playrightd` and capture a single Set-of-Mark snapshot at the end:

```bash
playright do \
  'open http://localhost:3000/login' \
  'fill @1 "dev@playright.dev"' \
  'fill @2 "supersecret"' \
  'click @3' \
  'wait --url "**/dashboard"' \
  --snap
```

- Mid-batch navigations refresh the `@ref` table automatically between steps.
- Pause inside a batch with `'wait 600'` (`'wait --ms 600'` or `'wait 600ms'`), or wait conditionally with `'wait --text "Saved"'`, `'wait --url "**/dashboard"'`, or `'wait --selector ".toast"'`.
- If step `i` fails, `playrightd` halts immediately and returns `failed_step_index`, top 3 `near_matches`, `telemetry_delta` (new console errors + HTTP `>= 400` response bodies + Next.js/Vite error overlays), and an annotated failure `.webp`.

## `@N` Accessibility Refs & Set-of-Mark Context Capsules

Every `open` and `snap` renders two WebP images and a compact (~300–800 token) Context Capsule:

- **Annotated Frame (`Frame: .../0001.webp`)**: Interactive controls (piercing open `shadowRoot` trees and same-origin iframes) are overlaid with role-colored `@1..@N` pills (`#2563EB` buttons, `#059669` inputs, `#D97706` links, `#7C3AED` toggles/selects).
- **Raw Twin (`Raw: .../0001.raw.webp`)**: Identical capture without badges for checking typography, spacing, and visual alignment.

### 4-Tier `@ref` Resilience Across Re-Renders

When React/Vue/Svelte remounts DOM nodes between turns, `playright click @3` resolves through 4 fallback tiers:

1. Exact CDP `backendNodeId` (`isConnected` verified).
2. Unique `(role, accessible_name)` semantic match.
3. Compact non-positional CSS anchor (`#id`, `data-testid`, `[name]`, safe `a[href]`).
4. Spatial motion tracking (`< 120 px` drift) — or a structured `STALE_REF` error listing the top 3 `near_matches`.

You can also target elements directly without a prior `snap`:

```bash
playright click 'role=button[name="Accept"]'
playright click 'text=Sign In'
playright click '#submit'
```

## Auth Vault (`--as`) & Human-in-the-Loop Login

Authenticate once and reuse cookies + `localStorage` + `sessionStorage` across any parallel agent or test context in `< 5 ms`:

```bash
# Option 1: Open a visible browser for OAuth / SSO / 2FA human takeover
playright auth login admin http://localhost:3000/login --wait-url "**/dashboard*"

# Option 2: Save from an active CLI session
playright auth save admin

# Reuse in any session or test (stored in ~/.playright/profiles/<name>.json with 0600 perms)
playright open http://localhost:3000/billing --as admin --session feat-billing
```

In `@crewkit/playright` tests, pass `test.use({ as: 'admin' })` to inject the same Auth Vault profile.

## Agent Failure Capsules (`--reporter=agent`)

When running E2E tests under an AI coding agent, `--reporter=agent` emits compact, self-contained failure capsules so the agent can diagnose and fix bugs in one turn without re-running:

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

## Live Monitoring & Inspection (`top`, `watch`, `record`)

### `playright top` — Live Resource Monitor

Inspect daemon, Chromium, WebKit, web server, session, and test worker CPU/RSS in real time:

```bash
playright top                # interactive terminal dashboard (2s refresh)
playright top --once         # single human-readable report
playright top --json         # single JSON snapshot for an agent
playright top --json --watch # streaming JSON Lines
```

Snapshots intentionally omit page titles, URLs, environment values, and command lines.

### `playright watch` — Live Mission Control v2

Launch a token-authenticated, CSP-hardened (`X-Frame-Options: DENY`, zero-`innerHTML`, loopback `Host` DNS-rebinding guard) local web dashboard displaying live WebP thumbnails of all active agent tabs:

- **Interactive Live Takeover**: Click directly on the live frame, navigate via the URL bar (`http://`/`https://` strictly validated, Go/Reload), send keys via the keyboard quick-bar (`Enter`, `Tab`, `Escape`, `Backspace`), and toggle session Pin/Unpin to prevent hibernation eviction.
- **Synchronized Inspector & 1-Click Export**: Switch between `Refs`, `Console`, `Network`, and `Export Spec` tabs (all console/network telemetry and exported specs are automatically secret-redacted), with 1-click **Copy Spec** and **Copy Prompt for AI** buttons.

```bash
playright watch --port 0
```

### `playright record` & `playright export-test`

Turn exploratory debugging or manual clicks straight into permanent `@crewkit/playright` tests:

```bash
# Interactive headful recording
playright record http://localhost:3000 -o tests/smoke.spec.ts --as admin

# Convert an exploratory CLI session into a deduplicated spec
playright export-test tests/checkout.spec.ts --name "completes checkout"
```

### Time-Travel Debugger & "Copy Prompt for AI" (`playright show-trace`)

Open any `trace.zip` with `playright show-trace <path>` to scrub frame-by-frame through synchronized screenshots, locator highlight overlays, DOM/ARIA snapshots, console logs, and network events. Click **"Copy Prompt for AI"** to export a deterministic, secret-redacted Markdown debugging bundle ready to paste into an AI assistant.

### Autonomous QA (`playright explore` & `playright generate`)

- **Exploratory Bug Hunter (`playright explore <url>`)**: Performs a bounded same-origin BFS crawl on the warm daemon (`--max-pages`, `--max-depth`, `--as <profile>`), supports `--audit <a11y,perf,security|all>`, dual-engine YIQ visual drift via `--engines chromium,webkit`, redacted WebP bug captures (`--capture-bugs`), XSS-safe HTML reports, and optional deterministic smoke test generation (`--emit-tests`).
- **Test-from-a-Sentence (`playright generate "<prompt>"`)**: Compiles natural-language user journeys (EN/FR) into zero-AI-runtime `@crewkit/playright` specs and verifies steps live on `playrightd` (`--verify`). Deterministic parsing is the default; pass `--llm` (with `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `PLAYRIGHT_LLM_BASE_URL` for Ollama + optional `--llm-model`) for opt-in LLM step planning backed by strict action allowlisting and API key redaction.

### Self-Healing (`playright fix`) & Agent Visual Review (`playright review --json`)

- `playright fix --dry-run` / `--apply` previews or applies confidence-scored locator healing patches from `test-results/.playright-heal.json`.
- `playright review --json` exposes structured visual diff and `--matrix` group metadata so agents can inspect regressions without launching a browser UI.

## Embedded MCP Server & Agent Skill Integration

### 23-Tool Multi-Session Stdio MCP Server (MCP v2)

Wire Claude Code, Cursor, or Windsurf directly to the `playright` binary in one command:

```bash
playright mcp install                         # auto-configures Claude (~/.claude.json) & Cursor
playright mcp install --target windsurf       # or --config-path <file> / --print
```

Manual MCP config:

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

Exposed tools (bounded to 32 sessions, 16 tabs/session, strict `http://`/`https://` URL validation on navigation/batch open steps, automatic secret redaction on audit/export/AI prompt outputs, and automatic EOF teardown):
- **Sessions & Tabs (8)**: `browser_session_create`, `browser_session_list`, `browser_session_close`, `browser_session_pin`, `browser_tab_new`, `browser_tab_list`, `browser_tab_select`, `browser_tab_close`
- **Actions, Batching & Waits (10)**: `browser_navigate`, `browser_snapshot`, `browser_click`, `browser_fill`, `browser_type`, `browser_press`, `browser_batch`, `browser_wait_for`, `browser_evaluate`, `browser_screenshot`
- **Telemetry, Audits & Export (5)**: `browser_console`, `browser_network`, `browser_audit`, `browser_export_test`, `browser_ai_prompt`

### Agent Skill (`SKILL.md`)

For shell-capable coding agents (Claude Code, Codex, Antigravity), PlayRight installs `skills/playright/SKILL.md` into `~/.agents/skills/playright` and mirrors it to `$CLAUDE_CONFIG_DIR/skills/playright` (or `~/.claude/skills/playright`) when present, teaching agents the 1-turn `do` + Auth Vault + Telemetry Delta + `.webp` inspection loop.
