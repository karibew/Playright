---
title: Getting Started
description: Install PlayRight, write your first test, and run an existing Playwright repository drop-in with zero config changes.
navOrder: 2
---

# Getting Started

This guide walks through installing PlayRight, verifying your environment, running your first test, and running an existing `@playwright/test` repository as a drop-in.

## Prerequisites

- **OS**: macOS (Apple Silicon or Intel, Chromium + native WebKit) or Linux x86_64/arm64 (glibc, Chromium).
- **JS Runtime**: **Bun** (primary, fastest) or **Node.js >= 22.18.0** (native TypeScript via `stripTypeScriptTypes`, zero transpiler setup).

## 1. Install PlayRight

Install `@crewkit/playright` in your project:

```bash
# Bun
bun add -d @crewkit/playright

# npm
npm i -D @crewkit/playright
```

Download the release-pinned `chrome-headless-shell` (or let the first daemon start do it automatically) and verify your environment:

```bash
playright install chromium
playright doctor
```

`playright doctor` runs 8 health checks: runtime directory (`0700`, `<= 100 B` socket path), `playrightd` daemon health, Chromium binary, macOS WebKit helper, `@crewkit/playright` SDK, JS runtime, Auth Vault, and MCP/skill installation, plus a disk usage summary.

## 2. Scaffold a New Project

Create a ready-to-run `playright.config.ts`, an example spec, and the SDK link in one command:

```bash
playright init --yes
```

Or write your own config and test file manually:

```ts
// playright.config.ts
import { defineConfig, devices } from '@crewkit/playright';

export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  retries: process.env.CI ? 2 : 0,
  reporter: [['list'], ['html', { open: 'never' }]],
  use: {
    baseURL: 'http://127.0.0.1:3000',
    trace: 'retain-on-failure',
    video: 'retain-on-failure',
  },
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
    // On macOS, add native WKWebView with zero extra browser downloads:
    // { name: 'webkit', use: { ...devices['Desktop Safari'], engine: 'webkit' } },
  ],
});
```

```ts
// tests/home.spec.ts
import { test, expect } from '@crewkit/playright';

test('loads home page and submits newsletter', async ({ page }) => {
  await page.goto('/');
  await expect(page).toHaveTitle(/Acme/);

  await page.getByLabel('Email').fill('dev@acme.dev');
  await page.getByRole('button', { name: 'Subscribe' }).click();
  await expect(page.getByRole('status')).toHaveText('Subscribed!');
});
```

Run the suite against warm daemon contexts:

```bash
playright test
```

## 3. Run an Existing Playwright Repo Drop-In

You do **not** need to rewrite a single file to try PlayRight on an existing Playwright repository. Just run:

```bash
playright test
```

PlayRight automatically:

1. **Discovers `playwright.config.ts` / `.js` / `.mjs`** when no `playright.config.*` is present.
2. **Resolves `@playwright/test` to PlayRight's SDK** — under **Bun**, PlayRight injects a `--preload` (`Bun.plugin` `build.module`) hook so `@playwright/test`, `@playright/test`, and `@crewkit/playright` resolve to PlayRight's SDK before any local `node_modules/@playwright/test`; under **Node.js**, a module resolution hook handles the same transparent aliasing.
3. **Leases warm daemon contexts** — tests run against `playrightd` with shared worker budgeting, automatic webServer leasing, and zero cold browser launches.

If you want to inspect the test list before executing anything:

```bash
playright test --list
```

## 4. Configure `webServer` Sharing

For local dev servers, point `webServer.url` at a loopback address with port `0` so `playrightd` allocates a dynamic `PORT` per worktree and shares the running server across concurrent runs:

```ts
export default defineConfig({
  webServer: {
    command: 'next dev --hostname 127.0.0.1',
    url: 'http://127.0.0.1:0/health',
    env: { APP_MODE: 'test' },
  },
});
```

When a single dynamic server is configured, hooks and workers automatically receive `PORT` and the resolved server origin as the default `baseURL`. Dynamically allocated servers stay warm for `30` seconds after the last run (configurable via `[daemon] web_server_idle_secs` in `~/.playright/config.toml`).

## 5. Daemon Configuration (`~/.playright/config.toml`)

PlayRight works out of the box with sensible defaults. Override daemon, memory, Chromium, settle, vision, or disk retention settings in `~/.playright/config.toml`:

```toml
[daemon]
idle_timeout_secs = 1800
max_workers = 4             # Default: min(cores/2, RAM/4 GiB), clamped to 1..8
max_web_servers = 2
web_server_idle_secs = 30

[memory]
max_hot_tabs = 4
prewarmed_contexts = 1
freeze_after_secs = 30
hibernate_after_secs = 600
respect_macos_memory_pressure = true

[engines.chromium]
binary_path = "auto"
headless = true
gpu = false                 # Software rendering in headless saves ~250 MB RSS
```

Environment overrides include `PLAYRIGHT_RUNTIME_DIR`, `PLAYRIGHT_MAX_WORKERS`, `PLAYRIGHT_MAX_HOT_TABS`, `PLAYRIGHT_FREEZE_SECS`, `PLAYRIGHT_HIBERNATE_SECS`, `PLAYRIGHT_DAEMON_IDLE_SECS`, `PLAYRIGHT_NO_HIBERNATE=1`, `PLAYRIGHT_HEADED=1`, `PLAYRIGHT_CHROME_GPU=1`, and `PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1`.

## Next Steps

- Evaluating a permanent migration? Read the [Migration Guide](./migration.md).
- Need interactive debugging (`--ui`, `--debug`, `show-trace`)? See [CLI & Reporters](./cli-and-reporters.md).
- Using PlayRight with Claude Code, Cursor, or Codex? See [Agent Workflows](./agent-workflows.md).
