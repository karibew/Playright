---
name: playright
description: Ultra-lightweight, agent-native browser automation and visual verification CLI backed by a single shared daemon (`playrightd`). Use whenever you need to open a local or remote web app, verify visual layout or CSS styling, click/fill forms, inspect network/console errors, or test user flows across isolated agent sessions without spawning heavy Playwright instances.
---

# PlayRight Agent Workflow

PlayRight gives your session an isolated browser context (`BrowserContext`) inside a single shared `playrightd` daemon. Idle sessions automatically freeze and hibernate to disk (`~50 KB` footprint) and transparently rehydrate on your next command.

## Core Principles (Fastest & Cheapest Token Path)

1. **Rely on Automatic Session Isolation**:
   - PlayRight automatically isolates your session via `PLAYRIGHT_SESSION`, `AGENT_SESSION_ID` / `CLAUDE_SESSION_ID` / `CODEX_THREAD_ID`, or your terminal TTY+parent PID signature.
   - Pass `--session <name>` only when intentionally spawning parallel sub-tabs or sharing a session explicitly.

2. **Use Auth Cloning Instead of Logging In Repeatedly**:
   - Once logged in during a session, save credentials with:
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
       'fill @1 "antoine@karibew.dev"' \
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

5. **Inspect the Annotated `.webp` Frame Visually**:
   - Every `open` and `snap` prints `Frame: ~/.playright/cache/frames/.../0001.webp` with numbered Set-of-Mark pills (`@1`, `@2`, `@3`) color-coded by role (blue = buttons, emerald = inputs, amber = links, violet = toggles/selects).
   - Open that `.webp` file directly with your file/image viewer whenever verifying layout, spacing, alignment, overlapping text, or visual bugs.

## Quick Command Reference

| Task | Command |
| :--- | :--- |
| Navigate & snap | `playright open http://localhost:3000` |
| Open with auth profile | `playright open http://localhost:3000/app --as admin` |
| Re-capture current page | `playright snap` (`--full` for full page, `--cached` when cold) |
| Batch actions | `playright do 'fill @1 "val"' 'click @2' --snap` |
| Single click / fill / key | `playright click @3 --snap`, `playright fill @2 "txt"`, `playright press Enter` |
| Run JS expression | `playright eval "document.title"` |
| Check logs & RAM | `playright console --errors`, `playright network --errors`, `playright status` |
| Keep session hot in RAM | `playright sessions pin` |
| Clean up session | `playright sessions close` |
| Run E2E test suite | `playright test --reporter=agent` |
| Dual-engine Safari check | `playright open http://localhost:3000 --engine webkit`, `playright diff-engines` |
| Export session to E2E spec | `playright export-test tests/flow.spec.ts` |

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
