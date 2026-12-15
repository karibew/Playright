---
title: CLI & Reporters
description: Complete reference for every playright CLI command, test runner flag, and all 9 built-in reporters.
navOrder: 4
---

# CLI & Reporters Reference

Every PlayRight capability ships inside a single binary: `playright`.

## Global Flags

Available on all commands:

| Flag | Description |
| :--- | :--- |
| `--session <id>` | Explicit session ID (overrides automatic per-terminal/agent isolation). |
| `--json` | Emit machine-readable JSON output. |
| `--quiet` | Suppress standard output on success. |
| `--timeout <ms>` | Override command or settle timeout in milliseconds. |
| `--strict-settle` | Fail on settle timeout instead of returning a partial Context Capsule. |
| `--engine <chromium\|webkit\|both>` | Select browser engine (`both` is supported on `open`). |
| `--headed` | Run browser windows visibly (sets `PLAYRIGHT_HEADED=1` when starting the daemon). |
| `--show-secrets` | Do not redact sensitive URL query parameters in human output. |

## Test Runner (`playright test`)

```bash
playright test [targets...] [options]
```

| Flag | Description |
| :--- | :--- |
| `--config <path>` | Path to `playright.config.ts` or `playwright.config.ts`. |
| `--workers <n>` | Maximum parallel workers for this run (bounded by daemon `max_workers`). |
| `--project <name>` | Run only the named project (and its `dependencies`). |
| `--grep <pattern>` | Run only tests whose title matches the regular expression. |
| `--grep-invert <pattern>` | Run only tests whose title does **not** match the regular expression. |
| `--shard <current/total>` | Run 1-based shard `current` of `total` (e.g. `--shard 1/4`), preserving dependency closure. |
| `--list` | Collect and print matching tests without executing them. |
| `--reporter <list>` | Comma-separated reporter names (e.g. `--reporter=list,html`). |
| `-u`, `--update-snapshots` | Update visual (`toMatchScreenshot` / `toHaveScreenshot`) and ARIA (`.aria.yml`) baselines. |
| `--retries <n>` | Override retry count for failed tests. |
| `--repeat-each <n>` | Run each test `n` times (sets `testInfo.repeatEachIndex`). |
| `--output <dir>` | Override `outputDir` for failure artifacts (default: `test-results`). |
| `-x`, `--max-failures <n>` | Stop after `n` failures (`-x` is shorthand for `--max-failures=1`; `0` disables). |
| `--global-timeout <ms>` | Maximum wall-clock time in ms for the entire test run (`0` disables). |
| `--forbid-only` | Fail the run if any `test.only` or `describe.only` is present. |
| `--last-failed` | Re-run only tests that failed in the previous run. |
| `--only-changed [ref]` | Run only test files changed since git `ref` (defaults to `HEAD`). |
| `--fail-on-flaky-tests` | Exit with code `1` if any test passes only on retry. |
| `--pass-with-no-tests` | Exit with code `0` when no tests match the filter. |
| `--debug` | Interactive debug mode: `workers=1`, headed browser, `timeout=0`, `PWDEBUG=1`. |
| `--ui` | Launch local UI Mode web dashboard (`--ui-host`, default `127.0.0.1`; `--ui-port`, default `0`). |

### Examples

```bash
# Run with 4 workers and agent failure capsules
playright test tests/ --workers=4 --reporter=agent

# Run shard 2 of 4 and emit a blob report for CI merging
playright test --shard=2/4 --reporter=blob

# List all non-flaky tests without running them
playright test --list --grep-invert "@flaky"

# Debug a single spec interactively (enables page.pause())
playright test tests/checkout.spec.ts --debug

# Launch local UI Mode dashboard
playright test --ui --ui-port 9325
```

## Reports, Traces & Recording Commands

### `playright show-report`

Serves and opens a self-contained HTML test report on loopback (`127.0.0.1:9323` by default, falling back to an ephemeral port if busy) with path-traversal protection and `Content-Security-Policy: sandbox` on `/data/*`.

```bash
playright show-report [report-dir] [--host 127.0.0.1] [--port 9323] [--no-open]
```

Respects `PLAYWRIGHT_HTML_REPORT`, `PLAYWRIGHT_HTML_HOST`, and `PLAYWRIGHT_HTML_PORT`.

### `playright show-trace`

Opens any Playwright or PlayRight `trace.zip` (Trace Viewer v7 format) in a built-in local Trace Viewer (`127.0.0.1:9324` by default) with pure-Rust DEFLATE decompression, zip-slip protection, and sandboxed `/resources/*` CSP.

```bash
playright show-trace test-results/checkout/trace.zip [--host 127.0.0.1] [--port 9324] [--no-open]
```

### `playright merge-reports`

Combines `blob` report archives from sharded CI runs offline into one or more final reports:

```bash
playright merge-reports ./blob-report --reporter=html,github
playright merge-reports ./blob-report -c playright.config.ts --output ./merged-results
```

### `playright codegen` & `playright record`

Open an interactive headed browser window and record user clicks, fills, and navigations directly into a `@crewkit/playright` TypeScript spec (password/card/OTP values and URL secrets are automatically replaced with `secret("PLAYRIGHT_...")` env lookups):

```bash
# Playwright-compatible codegen
playright codegen http://localhost:3000 -o tests/smoke.spec.ts --browser chromium --viewport-size 1280x720

# Native record command
playright record http://localhost:3000 -o tests/smoke.spec.ts --as admin --name "smoke flow"
```

### `playright export-test`

Compiles an interactive CLI session's recorded actions into a clean TypeScript spec:

```bash
playright export-test tests/checkout.spec.ts --name "completes checkout" [--no-assertions]
```

## Agent, Monitoring & Lifecycle Commands

| Command | Usage | Purpose |
| :--- | :--- | :--- |
| `open` | `playright open <url> [--as <profile>] [--viewport WxH] [--no-snap]` | Claim/rehydrate isolated context, load auth profile, navigate, smart-settle, snap. |
| `snap` | `playright snap [--full] [--raw] [--cached] [--no-som] [--out <path>]` | Capture Set-of-Mark WebP frame + refresh `@refs` (`--cached` serves cold tabs in `< 2 ms`). |
| `do` | `playright do '<step1>' '<step2>' ... [--snap]` | Execute batched actions sequentially in one IPC round-trip. |
| `click` / `fill` / `type` / `press` / `select` / `check` / `uncheck` / `hover` / `scroll` / `upload` / `wait` / `eval` / `back` / `forward` / `reload` | `playright click @3 --snap` | Single-step interactive browser actions with 6-step pre-action actionability and HMR-aware Smart Settle. |
| `auth` | `playright auth save\|login\|use\|list\|rm ...` | Save, capture via headed human takeover (`login`), inject (`--as`), or delete `0600` Auth Vault profiles. |
| `console` / `network` | `playright console [--errors] [--clear] [--limit 50]` | Inspect buffered console or network logs (`--errors` filters `>= 400` / exceptions). |
| `watch` | `playright watch [--port 0] [--no-open]` | Launch token-authenticated Live Mission Control web dashboard for all active sessions. |
| `top` | `playright top [--once] [--watch] [--json]` | Live CPU/RSS resource monitor for daemon, browsers, web servers, sessions, and test workers. |
| `status` | `playright status [--json]` | Daemon PID, uptime, Chromium/WebKit PIDs, RSS, and tab pool state. |
| `sessions` | `playright sessions list\|pin\|unpin\|close [<id>\|--all]` | Inspect `HOT`/`FROZEN`/`COLD` tabs, pin sessions against eviction, or close contexts. |
| `daemon` | `playright daemon start\|stop\|restart\|logs` | Explicit daemon lifecycle control and log tailing. |
| `diff-engines` | `playright diff-engines [--url <url>] [--as <p>] [--viewport WxH] [--threshold 0.15] [--out-dir <d>]` | Run Chromium vs native macOS `WKWebView` YIQ visual + bounding-box parity diff. |
| `init` | `playright init [--yes] [--dir <path>]` | Scaffold `playright.config.ts`, example spec, and SDK link. |
| `migrate` / `codemod` | `playright migrate [--dir <path>] [--dry-run] [--keep-playwright]` | Automated migration from `@playwright/test` to `@crewkit/playright`. |
| `install` | `playright install [chromium\|chrome-headless-shell\|webkit\|all] [--force] [--dry-run] [--latest]` | Download & SHA-256 verify managed `chrome-headless-shell` (or check macOS WebKit). |
| `upgrade` | `playright upgrade [--version <tag\|latest>] [--check] [--force]` | SHA-256 verified self-update for binary, WebKit helper, SDK, and skill. |
| `gc` | `playright gc [--dry-run] [--json]` | Reclaim expired, over-budget, and orphaned PlayRight runtime data. |
| `doctor` | `playright doctor [--json]` | Run 8 environment health checks and display managed disk usage. |
| `mcp` | `playright mcp --stdio` / `playright mcp install [--target all\|claude\|cursor\|windsurf] [--config-path <p>] [--print]` | Run embedded 12-tool stdio MCP server or wire PlayRight into IDE/agent configs. |

## Built-In Reporters

Configure reporters via `reporter` in `playright.config.ts` or `--reporter=<names>` on the CLI. Multiple reporters can run simultaneously (for example `[['list'], ['html', { open: 'never' }], ['junit', { outputFile: 'test-results/junit.xml' }]]`).

| Reporter | Output | Best For |
| :--- | :--- | :--- |
| `terminal` | Compact progress summary (`line` and `dot` alias to `terminal`). | Fast local terminal runs. |
| `list` | Real-time streaming one-line-per-test status with duration and project name. | Local development & CI logs. |
| `agent` | Structured **Agent Failure Capsules** with expected/received diff, top near matches on page, annotated SoM `.webp` path, and last telemetry events. | AI coding agents (Claude Code, Codex, Cursor). |
| `json` | Playwright-compatible JSON report (`outputFile` or stdout). | Custom dashboards and scripts. |
| `junit` | JUnit XML report (`outputFile` or stdout). | CI test result parsers (GitHub, GitLab, Buildkite, Jenkins). |
| `github` | Terminal/list output plus `::error` (failures), `::warning` (flaky retries), and `::notice` (slow tests via `reportSlowTests`). | GitHub Actions PR annotations. |
| `blob` | Portable archive per shard for offline merging via `playright merge-reports`. | Sharded CI matrices (`--shard=1/4`). |
| `html` | Self-contained XSS-safe HTML dashboard with copied `data/` attachments, inline `<video>` players, and trace links (`outputFolder`, `open`: `'always' \| 'never' \| 'on-failure'`, `host`, `port`). | Team review & CI artifacts (`playright show-report`). |
| `null` | Suppresses all reporter output. | Benchmarks or programmatic wrappers. |
