---
name: playright
description: Ultra-lightweight, agent-native browser automation and visual verification CLI backed by a single shared daemon (`playrightd`). Use whenever you need to open a local or remote web app, verify visual layout or CSS styling, click/fill forms, inspect network/console errors, watch agent sessions live, or run/migrate Playwright E2E suites.
---

# PlayRight Agent Workflow

PlayRight gives your session an isolated browser context (`BrowserContext`) inside a single shared `playrightd` daemon. Idle sessions automatically freeze and hibernate to disk (`~50 KB` footprint) and transparently rehydrate on your next command.

## Core Principles (Fastest & Cheapest Token Path)

1. **Rely on Automatic Session Isolation**:
   - PlayRight automatically isolates your session via `PLAYRIGHT_SESSION`, `AGENT_SESSION_ID` / `CLAUDE_SESSION_ID` / `CODEX_THREAD_ID`, or your terminal signature (TTY + terminal session id).
   - Pass `--session <name>` only when intentionally spawning parallel sub-tabs or sharing a session explicitly.

2. **Use Auth Cloning & Human Takeover Instead of Repeating Logins**:
   - Let a human complete OAuth/SSO/2FA interactively once in a visible window:
     ```bash
     playright auth login admin http://localhost:3000/login --wait-url "**/dashboard*"
     ```
   - Or capture from an active CLI session:
     ```bash
     playright auth save admin
     ```
   - Open fresh sessions pre-authenticated in `< 5 ms`:
     ```bash
     playright open http://localhost:3000/dashboard --as admin
     ```

3. **Batch Multi-Step Interactions in One Round-Trip (`playright do`)**:
   - Never burn 4 separate shell turns for a login or checkout form. Batch actions inside `playrightd` and capture a single Set-of-Mark screenshot at the end:
     ```bash
     playright do \
       'fill @1 "dev@playright.dev"' \
       'fill @2 "supersecret"' \
       'click @3' \
       'wait --url "**/dashboard"' \
       --snap
     ```
   - Pause inside a batch with `'wait 600'` (same as `'wait --ms 600'`; `600ms` also works). `wait --text`, `--url` and `--selector` wait for a condition instead.
   - A failed step reports the failing step index and, whenever a frame could be captured, `Failure frame: <path>`.

4. **Read the Telemetry Delta Before Guessing**:
   - Every response returns only **new** errors since your last command:
     - `console.error` and uncaught JS exceptions
     - HTTP `>= 400` responses including method, URL, status, and the first 512 bytes of response body
     - Extracted Next.js / Vite compiler & runtime error overlays

5. **Inspect Visually or Open Live Mission Control**:
   - Every `open` and `snap` prints `Frame: ~/.playright/cache/frames/.../0001.webp` with numbered Set-of-Mark pills (`@1`, `@2`, `@3`) color-coded by role (blue = buttons, emerald = inputs, amber = links, violet = toggles/selects).
   - Each frame also has an unannotated twin on the next line: `Raw: .../0001.raw.webp` (same capture, no pills). Read the `Frame:` to pick a target, the `Raw:` to judge typography, contrast and alignment.
   - `playright snap --full` scrolls the page once first, so lazy / reveal-on-scroll sections are painted in the capture.
   - Run `playright watch` (Mission Control v2) to inspect all live agent tabs, navigate/press/pin/unpin interactively, inspect secret-redacted `Refs`/`Console`/`Network`/`Export Spec` tabs, and copy specs or redacted AI prompts in 1 click, or pass `--headed` on daemon start to show visible Chromium/WebKit windows.

## Targeting Elements

| Target | Example | Notes |
| :--- | :--- | :--- |
| Ref from the last capsule | `playright click @3` | Fastest. Refs are renumbered by every command that returns a ref list. |
| Role + accessible name | `playright click 'role=button[name="Accept"]'` | Also `role=link[name='Sign In']`, `role=button[name=Accept]`, `role=button:Accept`. Add `[exact]` to disable substring matching. |
| Visible text | `playright click 'text=Sign In'` | Prefers visible, interactive controls; never matches hidden duplicates while a visible one exists. |
| CSS selector | `playright click '#submit'` | Any selector `querySelector` accepts (pierces shadow DOM and same-origin iframes). |

- `unknown ref '@70' (refs rebuilt by: …; previously [button] "Accept" — now @68)` means the ref table changed since you read it: use the ref it names, or one from `Near matches on page:`.
- `--timeout <ms>` bounds the whole action, including waiting for the element; `--force` skips the stability, hit-test and disabled checks (the element must still exist and be displayed).
- Human output redacts secret-looking URL query values (`?token=[REDACTED]`, `code`, `key`, `*_token`, …). Pass `--show-secrets` to print them (MCP: `PLAYRIGHT_MCP_SHOW_SECRETS=1`); `--json` output, `eval` results, locator query values and exported code are never redacted.

## Quick Command Reference

| Task | Command |
| :--- | :--- |
| Navigate & snap | `playright open http://localhost:3000` |
| Visible browser window | `playright --headed open http://localhost:3000` |
| Human-in-the-loop OAuth | `playright auth login admin http://localhost:3000/login` |
| Open with auth profile | `playright open http://localhost:3000/app --as admin` |
| Live Mission Control UI | `playright watch` |
| Re-capture current page | `playright snap` (`--full` for full page, `--cached` when cold) |
| Batch actions | `playright do 'fill @1 "val"' 'click @2' --snap` |
| Single click / fill / key | `playright click @3 --snap`, `playright fill @2 "txt"`, `playright press Enter` |
| Run JS expression | `playright eval "document.title"` |
| Wait | `playright wait 600`, `playright wait --text "Saved"`, `playright wait --url "**/dashboard"` |
| Check logs & RAM | `playright console --errors`, `playright network --errors`, `playright status` (`0 matched / N recorded` = nothing matched your filter, not an empty log) |
| Dual-engine Safari check | `playright open http://localhost:3000 --engine both`, `playright diff-engines` |
| Init / codemod project | `playright init --yes`, `playright codemod .` |
| Install browser / doctor | `playright install chromium`, `playright upgrade`, `playright doctor` |
| Install MCP config | `playright mcp install` (`--target all\|claude\|cursor\|windsurf`, `--config-path <path>`, `--print`) |
| Export or record E2E spec | `playright export-test tests/flow.spec.ts`, `playright record http://localhost:3000 -o tests/flow.spec.ts` |
| Run `@crewkit/playright` E2E suite | `playright test --reporter=agent` |
| Built-in Quality Gates (`v0.6`) | `playright test --audit=all` (`a11y`, `perf`, `security`, or `all`) |
| Flake quarantine & watch (`v0.6.1`) | `playright flakes`, `playright test --quarantine`, `playright test --watch` |
| Autonomous QA (`v0.6.2`–`v0.9`) | `playright explore <url> --audit=all --engines=chromium,webkit --capture-bugs --emit-tests`, `playright generate "<prompt>" [--llm] --verify` |
| Smart selection & mock vault (`v0.7`) | `playright test --impacted --base origin/main --mock=auto`, `playright mock verify` |
| Viewport/theme matrix & review (`v0.8`) | `playright test --matrix`, `playright review [--json]` (`[5] Matrix Grid`) |
| Time-Travel trace & AI prompt (`v0.9`) | `playright show-trace <trace.zip>` (frame scrubber + 1-click redacted "Copy Prompt for AI") |
| Self-healing locators | `playright fix --dry-run`, `playright fix --apply` |
| Regression diff & CI summary (`v1.1`–`v1.4`) | `playright compare <base> <head> --markdown --fail-on-regression`, `playright ci-summary test-results --step-summary` |

### Test-runner facts worth knowing

- **Exported specs keep credentials out.** Values typed into fields recognised as password, one-time-code or card fields are replaced by `secret("PLAYRIGHT_SECRET")` (then `_2`, `_3`…), and credentials in a visited URL by `secret("PLAYRIGHT_URL_<PARAM>")` (a second value under the same name gets `_2`); set those variables before running the spec. Detection is heuristic: review a spec before sharing it.
- After a session was hibernated (idle) or the daemon restarted, a ref without a name, or one sharing its role and name with another control, fails with `STALE_REF`: run `snap` and use the new refs.
- A bare `role=button` that matches several controls fails with `STRICT_MODE_VIOLATION`: add `[name="…"]` or use an `@N` ref.
- **First screenshot run fails by design.** A missing `toMatchScreenshot` / `toHaveScreenshot` baseline is written and the test fails; review the image, then re-run or pass `-u` to accept baselines.
- **`page.goto()` returns the real HTTP status** (`null` for `data:` / `about:` documents) and waits for the `load` event, as Playwright does; a click waits only for the navigation it started to commit. `use: { settleMode: 'smart' }` (or `{ waitUntil: 'smart' }` on one `goto`) also waits for the network and the DOM to go quiet.
- **A test timeout stops the test body**: pending calls reject and later commands for that test are refused.
- **WebKit capabilities**: On macOS 14+, WebKit uses a per-context native loopback HTTP/CONNECT/WebSocket proxy covering images, scripts, stylesheets, forms, workers, subframes, `setOffline`, and `httpCredentials` (bare loopback and macOS < 14 fall back seamlessly to the JS wrapper); `emulateMedia` (`media`, `colorScheme`, `reducedMotion`, `forcedColors`, `contrast`) and `locale`/`timezoneId` are supported. `page.pdf()`, `newCDPSession()`, `setGeolocation()`, `userAgent`, `isMobile`, and `hasTouch` reject with `UnsupportedByEngine`.

## Built-In MCP Mode (23 Tools — MCP v2)

If your environment requires MCP tools rather than shell commands, configure:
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

Exposes **23 tools** with strict `http://`/`https://` URL validation and automatic secret redaction:
- **Sessions & Tabs (8)**: `browser_session_{create,list,close,pin}`, `browser_tab_{new,list,select,close}`
- **Actions, Batching & Waits (10)**: `browser_{navigate,snapshot,click,fill,type,press,batch,wait_for,evaluate,screenshot}`
- **Telemetry, Audits & Export (5)**: `browser_{console,network,audit,export_test,ai_prompt}`
