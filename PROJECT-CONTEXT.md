# PlayRight — Project Context

## Purpose & Vision

PlayRight is a **local-first, low-footprint browser daemon (`playrightd`), CLI, MCP server, and drop-in Playwright-compatible E2E test runner (`@crewkit/playright`)** built for running many concurrent AI browser agents and E2E test suites on a single developer machine without RAM/CPU blowups, orphan processes, or disk bloat.

- **Maintainers:** Antoine (`antoinerg05`) and Loïc (`ricoloic`), expanding to Karibew engineers and public OSS users.
- **Core differentiator:** Single shared daemon (`playrightd`) with Hot/Frozen/Cold tab hibernation, dual-engine support (Chromium CDP + native macOS `WKWebView` / iOS Simulator Safari), Set-of-Mark vision snapshots, built-in quality gates, unified regression diff (`playright compare`), turnkey CI/PR summaries (`playright ci-summary`), 23-tool stdio MCP v2 (`playright mcp`), Mission Control v2 (`playright watch`), flake tracking, cross-viewport/theme matrix & visual review grid, Time-Travel debugger with redacted AI prompt export, autonomous QA (`explore`, `generate --llm`), smart test selection (`--impacted`), and deterministic network mock vaults (`playright mock`).
- **Repository:** `https://github.com/karibew/Playright`

## Technology Stack & Monorepo Layout

- **Rust workspace (`Cargo.toml`, edition 2021, v1.4.0 + post-v1.4.0 `main`):**
  - `crates/playright-protocol` — Wire framing (MessagePack `'M'` / JSON `'J'`), `RpcRequest`, `RpcResponse`, `Command`, `ErrorCode`, `LocatorChain`, `BatchStep`
  - `crates/playright-engine` — Engine-agnostic `BrowserEngine` / `EngineContext` / `EnginePage` traits and injected DOM/locator JS (`dom_js.rs`, `locator_js.rs`)
  - `crates/playright-cdp` — Custom minimal CDP client over FD 3/4 pipe + Chromium process supervisor
  - `crates/playright-vision` — Pure-Rust RGBA processing, WebP encoding, Set-of-Mark (SoM) badge compositor, YIQ perceptual diff
  - `crates/playright-daemon` — `playrightd` runtime (session resolver, LRU hibernation, smart settle, auth vault, worker budget, managed web servers, disk retention, reaper, remote TCP daemon)
  - `crates/playright-webkit` — macOS-only `WKWebView` engine + iOS Simulator Safari driver (`xcrun simctl`), POSIX SHM frame ring, `build.rs` Swift compilation
  - `crates/playright-cli` — Single `playright` binary (agent CLI, daemon launcher, `playright mcp`, test runner coordinator, `watch`, `review`, `compare`, `ci-summary`, `flakes`, `explore`, `generate`, `fix`, `mock`, `top`, `gc`, `migrate`, `ios`)
- **TypeScript SDK (`packages/test`, `@crewkit/playright` v1.4.0 + post-v1.4.0 `main`):**
  - Drop-in `@playwright/test` API (`test`, `expect`, `Page`, `Locator`, `Frame`, `request`, `defineConfig`), Bun primary runtime + Node.js (`>= 22.18.0`) native TS fallback.
  - `packages/test/dist/` is tracked in Git and built via `node packages/test/scripts/build.mjs`.
- **Swift 6 helper (`swift/playright-webkit/main.swift`, `bridging.h`):**
  - macOS headless `WKWebView` helper compiled automatically by `crates/playright-webkit/build.rs`.
- **Distribution & CI:**
  - CI verification (Linux + macOS Apple Silicon) via `.github/workflows/ci.yml`
  - GitHub Releases + npm (`@crewkit/playright`) via `.github/workflows/release.yml`
  - Homebrew formula in `Formula/playright.rb`
  - Composite GitHub Action v2 in `action.yml`
  - Static documentation site in `docs/site/`

## Implementation Status (Shipped `v1.4.0` + Post-`v1.4.0` Parity Waves 1–4)

All 14 original Product Brainstorm ideas (GitHub Discussion #98), Phases 1–3, `LOT-01`–`LOT-05` (`v0.4.0`–`v0.9.0`), `v1.0.0` GA through `v1.4.0`, and post-`v1.4.0` Playwright parity Waves 1–4 (`#168`–`#220`) are shipped on `main`:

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
- **v1.0.0–v1.0.1 (`#156`, `#158`):** General Availability (510/510 dual-engine workspace tests, portable strict `.d.ts`, `JSHandle.evaluate` & `filechooser` reliability) plus security hardening (mock vault & trace redaction, atomic `0o600` symlink-safe writes, opaque-origin audit safety, loopback `Host` DNS-rebinding guards, 100% zero-`innerHTML` web UIs).
- **v1.1.0 (`#160`):** Unified Regression Diff Engine (`playright compare <base> <head>`) comparing status, flake, duration, a11y, security, Core Web Vitals, and visual diffs offline with `--json`/`--markdown`/`--out`/`--fail-on-regression`.
- **v1.2.0 (`#162`):** Mission Control v2 (`playright watch`) with live interactive URL/keyboard/pin takeover, synchronized redacted `Refs`/`Console`/`Network`/`Export Spec` inspector tabs, and 1-click Copy Spec / Copy Prompt for AI.
- **v1.3.0 (`#164`):** MCP v2 expanding `playright mcp` to 23 tools (`browser_batch`, `browser_audit`, `browser_export_test`, `browser_ai_prompt`, `browser_session_pin`, `browser_wait_for`) with strict URL validation and secret redaction.
- **v1.4.0 (`#166`):** Turnkey CI & PR Summary Generator (`playright ci-summary`), Composite GitHub Action `action.yml` v2 (`audit`, `impacted`, `base-ref`, `mock`, `matrix`, `quarantine`, `step-summary`), and Agent Skill `skills/playright/SKILL.md` v1.4.
- **Post-v1.4.0 (`main` Unreleased — Waves 1–4, `#168`–`#220`):** ~45 merged Playwright parity & reliability fixes across PRs `#171`, `#186`, `#193`, `#194`, `#208`, `#216`, and `#221` validated against unmodified upstream E2E suites (`nasa/openmct`, `facebook/lexical`, `actualbudget/actual`, `chakra-ui/zag`, `TanStack/router`, `remix-run/react-router`, `ueberdosis/tiptap`, `xyflow/xyflow`, `radix-ui/primitives`, `sveltejs/kit`, `floating-ui/floating-ui`, `tldraw/tldraw`, `withastro/astro`).

## Key Verification & Build Commands

- **SDK build:** `nice -n 19 node packages/test/scripts/build.mjs`
- **SDK typecheck:** `bunx --package=typescript@5.8.2 tsc --noEmit --strict packages/test/dist/index.d.ts packages/test/test.d.ts`
- **Clippy (CI gate):** `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (use `-j 1` on thermally constrained laptops)
- **Targeted Rust test:** `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`
- **Full Rust suite (final gate):** `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
- **Bench harness unit tests:** `node --test bench/parallel-agents/test/unit.test.mjs bench/parallel-agents/test/integration.test.mjs`

## Authoritative References & Current Status

- **Live system contracts:** [`ARCHITECTURE.md`](ARCHITECTURE.md) (covers Phases 1–3, `#92`–`#96`, disk retention, and `§7` Post-Phase 3 Subsystems `v0.4.0`–`v1.4.0`), mapped to source paths in [`PROJECT-MAP.md`](PROJECT-MAP.md).
- **Shared working rules:** [`AGENTS.md`](AGENTS.md) (referenced via `@AGENTS.md` from [`CLAUDE.md`](CLAUDE.md)).
- **Live team ownership:** GitHub Issues (`karibew/Playright`) — `v1.4.0` and parity Waves 1–4 (`#168`–`#220`) are complete; previously deferred backlog issues `#75` (Component Testing), `#85` (Windows), and `#86` (Firefox) are closed; active post-`v1.4.0` engineering tracks (`#222`–`#260`) are in flight across upstream Playwright compatibility (`#222`–`#229`, `ricoloic`), in-daemon Flight Recorder (`#231`), parallel CDP hardening (`#235`), isolated-world runtime & disk-spooled video (`#240`), impact-aware watch & streaming UI (`#244`), closed-loop verified healing & MCP test capsules (`#248`), Swift WebKit reliability & parity (`#251`), SIMD vision & coalesced framing (`#252`), and repo docs/build hygiene (`#253`).
