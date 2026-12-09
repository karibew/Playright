---
name: playright
description: Ultra-lightweight, agent-native browser automation and visual verification CLI backed by a single shared daemon (`playrightd`). Use whenever you need to open a local or remote web app, verify visual layout or CSS styling, click/fill forms, inspect network/console errors, watch agent sessions live, or run/migrate Playwright E2E suites.
---

# PlayRight Agent Workflow

PlayRight gives your session an isolated browser context (`BrowserContext`) inside a single shared `playrightd` daemon. Idle sessions automatically freeze and hibernate to disk (`~50 KB` footprint) and transparently rehydrate on your next command.

## Core Principles (Fastest & Cheapest Token Path)

1. **Rely on Automatic Session Isolation**:
   - PlayRight automatically isolates your session via `PLAYRIGHT_SESSION`, `AGENT_SESSION_ID` / `CLAUDE_SESSION_ID` / `CODEX_THREAD_ID`, or your terminal TTY+parent PID signature.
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

4. **Read the Telemetry Delta Before Guessing**:
   - Every response returns only **new** errors since your last command:
     - `console.error` and uncaught JS exceptions
     - HTTP `>= 400` responses including method, URL, status, and the first 512 bytes of response body
     - Extracted Next.js / Vite compiler & runtime error overlays

5. **Inspect Visually or Open Live Mission Control**:
   - Every `open` and `snap` prints `Frame: ~/.playright/cache/frames/.../0001.webp` with numbered Set-of-Mark pills (`@1`, `@2`, `@3`) color-coded by role (blue = buttons, emerald = inputs, amber = links, violet = toggles/selects).
   - Run `playright watch` to inspect all live agent tabs, WebP thumbnails, logs, and remote pointer clicks in a browser dashboard, or pass `--headed` on daemon start to show visible Chromium/WebKit windows.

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
| Check logs & RAM | `playright console --errors`, `playright network --errors`, `playright status` |
| Dual-engine Safari check | `playright open http://localhost:3000 --engine both`, `playright diff-engines` |
| Init / codemod project | `playright init --yes`, `playright codemod .` |
| Install browser / doctor | `playright install chromium`, `playright upgrade`, `playright doctor` |
| Install MCP config | `playright mcp install` (`--target all\|claude\|cursor\|windsurf`, `--config-path <path>`, `--print`) |
| Export or record E2E spec | `playright export-test tests/flow.spec.ts`, `playright record http://localhost:3000 -o tests/flow.spec.ts` |
| Run `@crewkit/playright` E2E suite | `playright test --reporter=agent` |

## Built-In MCP Mode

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
