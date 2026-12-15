---
title: PlayRight Documentation
description: Ultra-lightweight, agent-native browser runtime and zero-cold-start E2E test engine backed by a single shared Rust daemon.
navOrder: 1
---

# PlayRight

**PlayRight** (`v0.3.17`) is an ultra-lightweight, agent-native browser runtime and zero-cold-start E2E test engine. It replaces *N* redundant Node.js drivers and gigabytes of idle browser trees with **one `~11 MB` single-binary Rust control plane (`playrightd`)**, vision-first Set-of-Mark Context Capsules (`~300–800` tokens), a drop-in **`@crewkit/playright`** TypeScript test runner that leases warm browser contexts, and a **`336 KB`** zero-download native macOS `WKWebView` backend.

## Why PlayRight

Traditional browser automation stacks pay three compounding taxes when running parallel AI coding agents or tight local TDD loops:

| Tax | Traditional Playwright + Node MCP | PlayRight (`v0.3.17`, measured on Apple Silicon) |
| :--- | :--- | :--- |
| **Memory** | ~7,800 MB across 15 concurrent sessions | **348.3 MB total RSS** (`4` Hot/Frozen + `11` Cold hibernated sessions — ~95% less RAM) |
| **Cold Start** | ~3.8 s cold boot before test 1 starts | **1.56 s total wall time** for a 20-test parallel suite (`--workers=4`, 239.8 MB RAM); `< 20 ms` standby context claim |
| **Tokens & Round-Trips** | 20k–40k token DOM trees; 1 LLM turn per click/fill | **~300–800 token Context Capsules** with `@1..@N` Set-of-Mark WebP frames + 1-turn `playright do` batching |
| **WebKit Footprint** | ~400 MB third-party WebKit fork download | **336 KB Swift 6 helper** using system macOS `WebKit.framework` (201.3 MB RSS across 4 live contexts; 12 ms Retina captures) |

## Zero-Cold-Start Daemon Architecture

All CLI commands, embedded MCP stdio calls, and `@crewkit/playright` test workers connect to a single per-user `playrightd` daemon over a `0600` Unix domain socket (`~/.playright/playrightd.sock`):

```text
CLI (MsgPack) / MCP stdio (MsgPack) / @crewkit/playright workers (JSON)
                           │
            ~/.playright/playrightd.sock (0600)
                           ▼
                    playrightd (Rust)
  ┌─────────────────┬──────────────────┬──────────────────┐
  │ Session & Lease │ Hot/Frozen/Cold  │ Vision (SoM WebP │
  │ Manager         │ LRU Hibernation  │ & Rust YIQ Diff) │
  └─────────────────┴──────────────────┴──────────────────┘
                 │                            │
                 ▼                            ▼
     Chromium (CDP FD 3/4 pipe)     macOS WKWebView (Swift 6)
     shared chrome-headless-shell   336 KB helper + POSIX SHM
```

- **Shared Chromium (`--remote-debugging-pipe`)**: Headless runs use a release-pinned `chrome-headless-shell` with software rendering by default (dropping the ~250 MB GPU process). Isolated `BrowserContext`s are pre-warmed in the background so `open` and test leases start in milliseconds.
- **Native macOS WebKit (`WKWebView`)**: Lazy-launched on demand (`0 MB` overhead if you only use Chromium). Uses `WKWebsiteDataStore.nonPersistent()` per context, a native loopback HTTP/CONNECT/WebSocket proxy on macOS 14+, and a 4-slot POSIX shared-memory ring for `12 ms` Retina captures.
- **4-State Memory Lifecycle**: Tabs transition automatically through `PREWARMED → HOT → FROZEN → COLD`. Idle tabs freeze after 30 s and dehydrate to `~/.playright/hibernated/<id>.msgpack` (~50 KB RAM footprint) after 600 s or LRU overflow, rehydrating transparently on the next command.

## Quick Install

### npm / Bun (recommended for E2E suites)

```bash
# With Bun
bun add -d @crewkit/playright && bunx @crewkit/playright test

# Or with npm
npm i -D @crewkit/playright && npx @crewkit/playright test
```

### Homebrew (macOS / Linux)

```bash
brew install --HEAD --formula ./Formula/playright.rb
```

### curl / Source Installer

```bash
# Build and install playright, playright-webkit, ~/.playright/sdk/test, and SKILL.md from source
make install

# Verify installation, browser binaries, socket permissions, SDK, and JS runtime
playright doctor
```

On first daemon start (or explicitly via `playright install chromium`), PlayRight downloads and SHA-256 verifies the release-pinned `chrome-headless-shell` into `~/.playright/browsers/`. Upgrade at any time with `playright upgrade`.

## Explore the Documentation

- **[Getting Started](./getting-started.md)** — Install PlayRight, write your first test, and run an existing Playwright repo drop-in.
- **[Migrating from Playwright](./migration.md)** — Automated codemod (`playright migrate`), full API parity matrix, and known caveats.
- **[CLI & Reporters](./cli-and-reporters.md)** — Complete reference for every subcommand, `playright test` flag, and all 9 reporters.
- **[SDK API Reference](./api-reference.md)** — Locators, assertions, frames, network/HAR, WebSockets, handles, tracing, video, and browser launch APIs.
- **[Agent Workflows](./agent-workflows.md)** — `playright do` batching, `@N` Set-of-Mark refs, Auth Vault, failure capsules, `top`, `watch`, `record`, and MCP/skill setup.
- **[WebKit, Platforms & Security](./webkit-and-platforms.md)** — Native macOS `WKWebView` architecture, macOS/Linux/WSL2 support, and PlayRight's security model.
