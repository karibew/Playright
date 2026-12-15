# PlayRight — Project Context

## Purpose & Vision

PlayRight is a **local-first, low-footprint browser daemon (`playrightd`), CLI, MCP server, and drop-in Playwright-compatible E2E test runner (`@crewkit/playright`)** built for running many concurrent AI browser agents and E2E test suites on a single developer machine without RAM/CPU blowups, orphan processes, or disk bloat.

- **Maintainers:** Antoine (`antoinerg05`) and Loïc (`ricoloic`), expanding to Karibew engineers and public OSS users.
- **Core differentiator:** Single shared daemon (`playrightd`) with Hot/Frozen/Cold tab hibernation, dual-engine support (Chromium CDP + native macOS `WKWebView` / iOS Simulator Safari), Set-of-Mark vision snapshots, built-in quality gates, flake tracking, autonomous QA, smart test selection (`--impacted`), and deterministic network mock vaults (`playright mock`).
- **Repository:** `https://github.com/karibew/Playright`

## Technology Stack & Monorepo Layout

- **Rust workspace (`Cargo.toml`, edition 2021, v0.7.0):**
  - `crates/playright-protocol` — Wire framing (MessagePack `'M'` / JSON `'J'`), `RpcRequest`, `RpcResponse`, `Command`, `ErrorCode`, `LocatorChain`, `BatchStep`
  - `crates/playright-engine` — Engine-agnostic `BrowserEngine` / `EngineContext` / `EnginePage` traits and injected DOM/locator JS (`dom_js.rs`, `locator_js.rs`)
  - `crates/playright-cdp` — Custom minimal CDP client over FD 3/4 pipe + Chromium process supervisor
  - `crates/playright-vision` — Pure-Rust RGBA processing, WebP encoding, Set-of-Mark (SoM) badge compositor, YIQ perceptual diff
  - `crates/playright-daemon` — `playrightd` runtime (session resolver, LRU hibernation, smart settle, auth vault, worker budget, managed web servers, disk retention, reaper, remote TCP daemon)
  - `crates/playright-webkit` — macOS-only `WKWebView` engine + iOS Simulator Safari driver (`xcrun simctl`), POSIX SHM frame ring, `build.rs` Swift compilation
  - `crates/playright-cli` — Single `playright` binary (agent CLI, daemon launcher, `playright mcp`, test runner coordinator, `review`, `flakes`, `explore`, `generate`, `fix`, `mock`, `top`, `gc`, `migrate`, `ios`)
- **TypeScript SDK (`packages/test`, `@crewkit/playright` v0.7.0):**
  - Drop-in `@playwright/test` API (`test`, `expect`, `Page`, `Locator`, `Frame`, `defineConfig`), Bun primary runtime + Node.js (`>= 22.18.0`) native TS fallback.
  - `packages/test/dist/` is tracked in Git and built via `node packages/test/scripts/build.mjs`.
- **Swift 6 helper (`swift/playright-webkit/main.swift`, `bridging.h`):**
  - macOS headless `WKWebView` helper compiled automatically by `crates/playright-webkit/build.rs`.
- **Distribution & CI:**
  - CI verification (Linux + macOS Apple Silicon) via `.github/workflows/ci.yml`
  - GitHub Releases + npm (`@crewkit/playright`) via `.github/workflows/release.yml`
  - Homebrew formula in `Formula/playright.rb`
  - Composite GitHub Action in `action.yml`
  - Static documentation site in `docs/site/`

## Implementation Status (Verified at `v0.7.0`, commit `9713759`)

All 14 original Product Brainstorm ideas (GitHub Discussion #98) and Phases 1–3 + `v0.4.0`–`v0.7.0` tracks are shipped and live:

- **v0.3.10–v0.3.17:** Full Playwright parity (locators, expect, fixtures, network/HAR/WS, storageState, frames, Aria YAML, video, trace v7, HTML/blob/merge reporters), worker budget (#94), `playright top` (#95), `playright gc` (#93), shared `webServer` leases (#96), process reaper (#92), dogfooding `trials/realistic-suite` (171/171 PASS Chromium + WebKit).
- **v0.4.0:** `playright migrate --report`, `action.yml`, `scripts/benchmark-release.mjs`, `docs/site/`, self-healing `playright fix`, 8-category flake diagnosis, multi-session/multi-tab `playright mcp` (17 tools).
- **v0.5.0:** Authenticated remote TCP daemon (`--listen`/`--remote`/`daemon connect ssh://...`) + macOS iOS Simulator Safari (`playright ios`, `--engine ios-safari`).
- **v0.5.1:** Interactive Visual Review UI (`playright review`) with 4 modes, keyboard shortcuts, atomic backups/undo, `--json` mode.
- **v0.6.0:** Built-in Quality Gates (`toPassAccessibilityAudit`, `toMeetPerformanceBudget`, `toPassSecurityAudit`, `--audit`).
- **v0.6.1:** Flake history & quarantine (`playright flakes`, `--quarantine`) + instant watch-on-save (`playright test --watch`).
- **v0.6.2:** Autonomous QA (`playright explore <url>`, `playright generate "<prompt>"`).
- **v0.7.0:** Smart Test Selection (`playright test --impacted`) + Deterministic Network Mock Vault (`playright mock`, `--mock`).

## Key Verification & Build Commands

- **SDK build:** `nice -n 19 node packages/test/scripts/build.mjs`
- **SDK typecheck:** `bunx --package=typescript@5.8.2 tsc --noEmit --strict packages/test/dist/index.d.ts packages/test/test.d.ts`
- **Clippy (CI gate):** `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (use `-j 1` on thermally constrained laptops)
- **Targeted Rust test:** `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`
- **Full Rust suite (final gate):** `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
- **Bench harness unit tests:** `node --test bench/parallel-agents/test/unit.test.mjs bench/parallel-agents/test/integration.test.mjs`

## Authoritative References & Verified Documentation Discrepancies

- **Live system contracts:** [`ARCHITECTURE.md`](ARCHITECTURE.md) (covers Phases 1–3, `#92`–`#96`, retention; `v0.4.0`–`v0.7.0` modules are mapped in [`PROJECT-MAP.md`](PROJECT-MAP.md) and `docs/specs/v0.6.*`–`v0.7.0`).
- **Shared working rules:** [`AGENTS.md`](AGENTS.md) (referenced via `@AGENTS.md` from [`CLAUDE.md`](CLAUDE.md)).
- **Live team ownership:** GitHub Issues (`karibew/Playright`) — `0` open PRs; `3` open `backlog` issues (`#75`, `#85`, `#86`).
- **Verified documentation discrepancies (tracked in [`PROJECT-ROADMAP.md`](PROJECT-ROADMAP.md) `LOT-01`):**
  1. [`CHANGELOG.md`](CHANGELOG.md) is missing the `## [0.7.0]` section despite `v0.7.0` being tagged and released.
  2. [`SECURITY.md`](SECURITY.md) still cites `Latest 0.3.x` as the supported version — requires maintainer confirmation of the intended support policy (e.g., latest `0.7.x` vs. rolling latest minor) before updating.
  3. [`README.md`](README.md) lines 1–186 are locked; `v0.6.0`–`v0.7.0` capabilities are not yet illustrated below line 186.
