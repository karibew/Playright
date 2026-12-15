# PlayRight — Project Context

## Purpose & Vision

PlayRight is a **local-first, low-footprint browser daemon (`playrightd`), CLI, MCP server, and drop-in Playwright-compatible E2E test runner (`@crewkit/playright`)** built for running many concurrent AI browser agents and E2E test suites on a single developer machine without RAM/CPU blowups, orphan processes, or disk bloat.

- **Maintainers:** Antoine (`antoinerg05`) and Loïc (`ricoloic`), expanding to Karibew engineers and public OSS users.
- **Core differentiator:** Single shared daemon (`playrightd`) with Hot/Frozen/Cold tab hibernation, dual-engine support (Chromium CDP + native macOS `WKWebView` / iOS Simulator Safari), Set-of-Mark vision snapshots, built-in quality gates, flake tracking, cross-viewport/theme matrix & visual review grid, Time-Travel debugger with redacted AI prompt export, autonomous QA (`explore`, `generate --llm`), smart test selection (`--impacted`), and deterministic network mock vaults (`playright mock`).
- **Repository:** `https://github.com/karibew/Playright`

## Technology Stack & Monorepo Layout

- **Rust workspace (`Cargo.toml`, edition 2021, v0.9.0 → preparing v1.0.0 GA):**
  - `crates/playright-protocol` — Wire framing (MessagePack `'M'` / JSON `'J'`), `RpcRequest`, `RpcResponse`, `Command`, `ErrorCode`, `LocatorChain`, `BatchStep`
  - `crates/playright-engine` — Engine-agnostic `BrowserEngine` / `EngineContext` / `EnginePage` traits and injected DOM/locator JS (`dom_js.rs`, `locator_js.rs`)
  - `crates/playright-cdp` — Custom minimal CDP client over FD 3/4 pipe + Chromium process supervisor
  - `crates/playright-vision` — Pure-Rust RGBA processing, WebP encoding, Set-of-Mark (SoM) badge compositor, YIQ perceptual diff
  - `crates/playright-daemon` — `playrightd` runtime (session resolver, LRU hibernation, smart settle, auth vault, worker budget, managed web servers, disk retention, reaper, remote TCP daemon)
  - `crates/playright-webkit` — macOS-only `WKWebView` engine + iOS Simulator Safari driver (`xcrun simctl`), POSIX SHM frame ring, `build.rs` Swift compilation
  - `crates/playright-cli` — Single `playright` binary (agent CLI, daemon launcher, `playright mcp`, test runner coordinator, `review`, `flakes`, `explore`, `generate`, `fix`, `mock`, `top`, `gc`, `migrate`, `ios`)
- **TypeScript SDK (`packages/test`, `@crewkit/playright` v0.9.0 → preparing v1.0.0 GA):**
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

## Implementation Status (Verified at `v0.9.0`, ready for `v1.0.0` GA)

All 14 original Product Brainstorm ideas (GitHub Discussion #98), Phases 1–3, and `LOT-01`–`LOT-05` (`v0.4.0`–`v0.9.0`) are shipped and live:

- **v0.3.10–v0.3.17:** Full Playwright parity (locators, expect, fixtures, network/HAR/WS, storageState, frames, Aria YAML, video, trace v7, HTML/blob/merge reporters), worker budget (#94), `playright top` (#95), `playright gc` (#93), shared `webServer` leases (#96), process reaper (#92), dogfooding `trials/realistic-suite` (171/171 PASS Chromium + WebKit).
- **v0.4.0:** `playright migrate --report`, `action.yml`, `scripts/benchmark-release.mjs`, `docs/site/`, self-healing `playright fix`, 8-category flake diagnosis, multi-session/multi-tab `playright mcp` (17 tools).
- **v0.5.0:** Authenticated remote TCP daemon (`--listen`/`--remote`/`daemon connect ssh://...`) + macOS iOS Simulator Safari (`playright ios`, `--engine ios-safari`).
- **v0.5.1:** Interactive Visual Review UI (`playright review`) with 4 modes, keyboard shortcuts, atomic backups/undo, `--json` mode.
- **v0.6.0:** Built-in Quality Gates (`toPassAccessibilityAudit`, `toMeetPerformanceBudget`, `toPassSecurityAudit`, `--audit`).
- **v0.6.1:** Flake history & quarantine (`playright flakes`, `--quarantine`) + instant watch-on-save (`playright test --watch`).
- **v0.6.2:** Autonomous QA (`playright explore <url>`, `playright generate "<prompt>"`).
- **v0.7.0:** Smart Test Selection (`playright test --impacted`) + Deterministic Network Mock Vault (`playright mock`, `--mock`).
- **v0.8.0 (`LOT-01`, `LOT-02`):** Cross-Viewport & Theme Matrix (`playright test --matrix[=<spec>]`), SDK matrix propagation (`testInfo.matrixCell`, collision-free baselines), unified `[5] Matrix Grid` mode in `playright review`, and rolling latest-minor `SECURITY.md` policy (#149, #150).
- **v0.9.0 (`LOT-03`, `LOT-04`, `LOT-05`):** Live Time-Travel Debugger scrubber with locator highlight overlays and 1-click redacted "Copy Prompt for AI" in `playright show-trace` (#152); Autonomous QA upgrades (`playright explore --audit/--engines/--capture-bugs` with dual-engine YIQ drift & `0600` WebP bug captures, and opt-in `playright generate --llm` with strict URL/size/timeout guardrails and allowlisted codegen) (#154); `ARCHITECTURE.md` §7 addendum and `docs/site/` sync.

## Key Verification & Build Commands

- **SDK build:** `nice -n 19 node packages/test/scripts/build.mjs`
- **SDK typecheck:** `bunx --package=typescript@5.8.2 tsc --noEmit --strict packages/test/dist/index.d.ts packages/test/test.d.ts`
- **Clippy (CI gate):** `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (use `-j 1` on thermally constrained laptops)
- **Targeted Rust test:** `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`
- **Full Rust suite (final gate):** `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
- **Bench harness unit tests:** `node --test bench/parallel-agents/test/unit.test.mjs bench/parallel-agents/test/integration.test.mjs`

## Authoritative References & Current Status

- **Live system contracts:** [`ARCHITECTURE.md`](ARCHITECTURE.md) (covers Phases 1–3, `#92`–`#96`, disk retention, and `§7` Post-Phase 3 Subsystems `v0.4.0`–`v0.9.0`), mapped to source paths in [`PROJECT-MAP.md`](PROJECT-MAP.md).
- **Shared working rules:** [`AGENTS.md`](AGENTS.md) (referenced via `@AGENTS.md` from [`CLAUDE.md`](CLAUDE.md)).
- **Live team ownership:** GitHub Issues (`karibew/Playright`) — `LOT-01`–`LOT-05` complete; `3` deferred `backlog` issues (`#75` Component Testing, `#85` Windows, `#86` Firefox BiDi); `v1.0.0` GA hardening in progress (`#156`).
- **Resolved post-v0.7.0 discrepancies:** `CHANGELOG.md` `0.7.0`–`0.9.0` backfilled, `SECURITY.md` updated to rolling latest minor release policy (`#149`), `README.md` capabilities updated strictly below locked line 186, and `docs/site/` synced with `v0.4.0`–`v0.9.0`.
