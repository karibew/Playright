# Changelog

All notable changes to PlayRight are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and PlayRight adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.6.0] - 2026-12-27

### Added
- **Upstream Playwright Fixture & Hook Compatibility (`#222`–`#229`, PR `#230`)**:
  - Added the upstream Playwright compatibility harness (`bench/upstream/`) verifying **66/66** upstream fixture, hook, and project-option behaviors (`run.mjs`, `cases.mjs`, `adapter.mjs`, `report.mjs`, `baseline.json`).
  - Implemented runner & SDK parity fixes for unnamed project fixture options (`#223`), config-helper suite hook registration guards (`#224`), premature exit-code-0 worker termination detection (`#225`), worker/automatic fixture lifecycle and scoping (`#226`–`#227`), suite hook failure attribution (`#228`), and `testInfo.skip` semantics (`#229`).

### Changed
- **Two-Pass Codebase, Runtime, Test Suite & CI Optimization (`PR #269`)**:
  - **Runtime & SDK performance**: cut TypeScript SDK worker cold boot by **-78.5%** via lazy chunk loading, reduced per-step IPC overhead by **-50%**, added a persistent worker pool, moved `playright-webkit` frame captures onto zero-copy POSIX SHM fenced with `SlotRetireGuard`, pre-installed reusable JS runtime stubs, and replaced regex overhead with a zero-dependency `GlobMatcher` (`crates/playright-engine/src/shared.rs`).
  - **Monolith decomposition**: split large source files into modular packages across `crates/playright-cdp/src/engine/`, `crates/playright-daemon/src/rpc/` + `redact.rs`, `crates/playright-cli/src/{local_http.rs,util.rs,results_common.rs}` + externalized `crates/playright-cli/assets/*.html`, and `packages/test/src/{apiRequest.ts,browserContext.ts,networkTypes.ts,pageObjects.ts,utils.ts,workerFixtures.ts}`.
  - **Test suite consolidation & CI speedup**: consolidated **69 → 10** workspace integration test binaries sharing `crates/playright-cli/tests/common/mod.rs` (`SharedDaemon`), improved CI caching, and expanded SDK unit/regression coverage to **104** tests under `packages/test/tests/`.
- **Refreshed `--release` Benchmarks & Documentation Sync**:
  - Updated `README.md`, `docs/assets/ram-benchmark.svg`, `PROJECT-ROADMAP.md`, `PROJECT-CONTEXT.md`, and `PROJECT-MAP.md` with verified Apple Silicon median-of-3 `--release` measurements:
    - **20-test E2E suite (`--workers=4`)**: **`721 ms`** (`0.72 s`) wall time at **`64.6 MB`** total RAM (down from `1,562 ms` / `239.8 MB`).
    - **15 concurrent sessions RSS**: **`188.5 MB`** total RSS (down from `348.3 MB`; **41× lighter · ~97.6% less RAM** vs ~7,800 MB Playwright).
    - **20-test dual-engine matrix (Chromium + WebKit)**: **`20/20`** passing at **`422.2 MB`** combined RSS (down from `591.0 MB`), **`206.6 MB`** for 4 live `WKWebView` contexts, and **`12 ms`** median `2560×1600` Retina SHM capture.
    - **Warm page open + settle & batching**: **`79 ms`** warm open + settle incl. CLI spawn (down from `111 ms`) and **`244 ms`** for a 3-step `playright do` batch + SoM + telemetry delta (down from `250 ms`).
    - **Shipped macOS release binaries & MCP**: **`19.3 MB`** Rust binary + **`456 KB`** Swift 6 WebKit helper, and **`26`** built-in `playright mcp` tools.

## [1.5.0] - 2026-12-19

### Added
- **Zero-Overhead In-Daemon Black-Box Flight Recorder (`#231`, `#232`, `#233`, `#234`, PR `#268`)**:
  - Per-`HOT`-tab bounded 6 MiB circular ring buffer (`playright-daemon/src/flight_recorder.rs`) recording actions, telemetry, ARIA snapshots, and WebP keyframes with zero disk I/O on passing runs and immediate zero-capacity eviction on `FROZEN`/`COLD`/`ReleaseTestContext`/`CloseSession`/shutdown (`ADR-001`).
  - Automatic Attempt-0 failure materialization of `playright show-trace`-compatible `.zip` bundles (`trace.trace` v7 NDJSON, `trace.network`, `resources/*.webp`) and redacted AI Failure Capsules (`failure-capsule.json`) with `0600`/`0700` permissions, ancestor symlink rejection, `retention-v1` ownership, and pre-storage `ADR-006` secret redaction (including DOM password fills on opaque selectors).
- **Isolated-World Locator Runtime & Disk-Spooled `VideoRecorder` (`#240`, `#241`, `#242`, `#243`, PR `#266`)**:
  - Dedicated `"playright"` isolated world in Chromium (`playright-cdp/src/isolated_world.rs`) eliminating `window.__pr_*` leakage in the main world while releasing all console/exception `RemoteObject` handles (`Runtime.releaseObject`).
  - Pre-installed version-stamped `LOCATOR_RUNTIME_INSTALL_JS` cutting per-step locator/query/assertion JS payloads by >99% (~65 KiB → <500 B) on Chromium & WebKit with automatic sentinel self-install and deep Shadow DOM / same-origin iframe `MutationObserver` wakeups.
  - `VideoRecorder` sequential `0600` `O_NOFOLLOW` disk spooling (`playright-daemon/src/video.rs`) inside `0700` `retention-v1` scratch dirs, keeping per-tab RAM < 512 KiB during capture and streaming `ffmpeg`/EBML-WebM finalization.
- **Sub-200ms Impact-Aware `--watch`, Exact-PID Cancellation & Live SSE `--ui` (`#244`, `#245`, `#246`, `#247`, PR `#267`)**:
  - Mtime-indexed `ImportGraphCache` + 50ms tree watch / 40ms burst coalescing (`impact.rs`, `watch_test.rs`) selecting impacted specs on direct edits, transitive imports, and `visitedRoutes` component changes with zero `git` spawns per save and strict artifact/report exclusion.
  - Async child test execution with instant exact-PID cancellation (`SIGTERM` → 150ms → `SIGKILL` + reap) and non-blocking TTY cbreak controls (`a`/`i`/`f`/`u`/`q`) with panic-safe `termios` restoration.
  - Live `GET /api/events` SSE streaming in `playright test --ui` (`ui_mode.rs`) with per-test results, `ADR-006`-redacted daemon step telemetry, exact-PID `POST /api/stop`, 1-click "Run Impacted", and zero-`innerHTML` UI rendering.
- **Closed-Loop `fix --verify`, Verified PR Suggestions & Native MCP Test/Heal Capsules (`#248`, `#249`, `#250`, PR `#263`)**:
  - `playright fix --verify` (`fix_cmd.rs`) with RAII `SpecRollbackGuard` atomic rollback, newline-safe single-line locator rewrites, ranked multi-candidate live verification, and `0600` `.playright-heal-verified.json` persistence.
  - `playright ci-summary` (`ci_summary_cmd.rs`) emits column-0 GitHub PR fenced ```` ```suggestion ```` blocks with `**[Verified PASS]**` badges, accurate `L<n>-L<n>` ranges, and CommonMark fence escalation.
  - Persistent reusable UDS/TCP `DaemonConn` with transparent reconnect and 3 new MCP v2 tools (`test_run`, `test_get_failure_capsule`, `test_heal_and_verify` — 26 tools total) with strict workspace confinement, image magic-byte validation, and `ADR-006` redaction.
- **Zero-Copy SHM → Fixed-Point SIMD YIQ Visual Diff & Coalesced Protocol Framing (`#252`, `#257`, `#258`, PR `#262`)**:
  - `playright-vision`: added zero-copy `diff_rgba_slices` and `encode_rgba_slice_lossless_webp` raw `RGBA8` entrypoints, plus safe-Rust row-level `memcmp`, per-pixel `u32` fast-paths, and Q16 fixed-point integer YIQ + 3×3 anti-aliasing checks.
  - `playright-webkit`: added `MappedSlot::as_slice` and `ShmRingReader::borrow_locked_slot` returning `&'a [u8]` tied to the locked slot lifetime with `1..=SHM_SLOT_BYTES` bounds validation.
  - `playright-protocol`: coalesced 4-byte LE header + payload into a single contiguous `write_all` in `write_frame`, added vectored `write_raw_frame` (`IoSlice`, partial-write-safe), and added `FrameReader` / `read_frame_with_buf` / `read_raw_frame_into` / `shrink_read_buffer` to shrink `>1 MiB` read buffer spikes back to `64 KiB` immediately after decoding.
- **Playwright Parity Waves 1–4 — SDK & Runner APIs (`#172`–`#220`, PRs `#186`, `#193`, `#208`, `#216`, `#221`)**:
  - Top-level `request` (`APIRequest`), `export default test`, and `chromium`/`webkit`/`firefox`/`errors`/`TimeoutError` exports from `@playwright/test` / `@crewkit/playright` (`#172`, `#200`, `#217`).
  - Structured argument serialization (`RegExp`, `Date`, `URL`, `Map`, `Set`, `BigInt`, `NaN`, `±Infinity`, `-0`, `undefined`, `Uint8Array`, `Error`) in `evaluate`, `waitForFunction`, and `addInitScript` (`#173`).
  - `locator.page()`, `locator.type()`, `locator.dispatchEvent()` (iframe realm-safe), `request.isNavigationRequest()`, `response.headerValues()`, `page.touchscreen.tap()`, `expect(promise).resolves`/`.rejects`, and `expect(locator).toContainClass()` (`#187`, `#191`, `#195`, `#198`, `#199`, `#203`, `#204`, `#211`).
  - `Page` EventEmitter aliases (`addListener`, `removeListener`, `removeAllListeners`), non-strict `Page`/`Frame` selector-shorthand methods, Playwright selector engine desugaring (`>>`, `:nth-match`, `:has-text`, `:text`, `:text-is`, `text=/regex/`, `nth=`, `id=`, `data-testid=`), and Shadow DOM piercing for `$`/`$$`/`waitForSelector` (`#175`, `#180`, `#182`, `#196`).
  - Suite/describe-level `test.skip(...)`, `test.fixme(...)`, and `test.fail(...)` variants; custom/option/overridden fixtures inside `beforeAll`/`afterAll` with LIFO teardown; standard `<spec>-snapshots/` fallback in `testInfo.snapshotPath`; percentage `workers` (`"50%"`), `-c` config flag alias, and extended `webServer` (`url`, `port`, `cwd`, `wait`) + default `use.baseURL` derivation (`#174`, `#192`, `#201`, `#206`, `#209`, `#213`, `#214`, `#218`, `#220`).

### Fixed
- **Parallel Chromium CDP Zero-Flake & Event-Wait Hardening (`#235`, `#236`, `#237`, `#238`, `#239`, PR `#264`)**:
  - Replaced per-action `Page.bringToFront` with per-session `Emulation.setFocusEmulationEnabled`, replaced the global 2048-slot broadcast channel with a per-`sessionId` `CdpEventDemux` (zero drops under burst load, atomic `closed` shutdown guard, `>1 MiB → 64 KiB` buffer shrink), added full OOPIF session initialization and originating-session dialog/route/filechooser routing, closed `tokio::sync::Notify` wait-after-unlock races, replaced busy-polling in load/popup waits with event-driven CDP lifecycle waits, and switched handle cleanup to O(1) `Runtime.releaseObjectGroup` + pipelined `DOM.describeNode`.
- **WebKit Reliability & Parity Pack (`#251`, `#254`, `#255`, `#256`, PR `#265`)**:
  - Added full US-QWERTY macOS Carbon HIToolbox keycode + DOM code mapping in `swift/playright-webkit/main.swift` (`0xFFFF` unknown fallback), non-resizing tiled `fullPage: true` screenshots via `WKSnapshotConfiguration.rect` + fractional DPR stitching, dedicated serial UDS write queue with `EINTR`/`EAGAIN` retry loops, race-free `transport.rs` pending-call failure + `>1 MiB → 64 KiB` buffer shrink, cross-origin `route.fulfill` CORS header injection + multi-page telemetry attribution in `proxy.rs`, and `[engines.webkit]` TOML/env config in `config.rs`.
- **Chromium CDP, Tracing & Engine Reliability (`#168`–`#170`, PR `#171`)**: focus `locator.press` targets without pointer scrolling or double-clicking (`#168`); preserve mouse clicks in touch-enabled Chromium contexts (`#169`); avoid recursive locator descriptions and encode Chromium viewport trace frames directly as JPEG (`#170`); scan only incoming pipe bytes when framing large CDP response bodies; recognize native `<label>` click forwarding; deliver `page` events before polling for additional popups; and avoid document probes after a no-wait keyboard press.
- **Battle-Test Parity & Actionability Fixes (`#176`–`#190`, `#197`, `#202`, `#205`, `#210`, `#212`, `#215`, `#219`, PRs `#186`, `#193`, `#208`, `#216`, `#221`)**:
  - Non-blocking `waitForURL`/`waitForNavigation` polling (eliminating daemon deadlocks), bounded query timeouts, and `waitUntil: 'commit'` handling (`#178`); treat `beforeunload` dialog opening/dismissal as navigation end so `click()` never stalls for 5s (`#202`).
  - `LocatorMode::Attached` for hidden `<input type="file">` in `setInputFiles()` (`#190`), `LocatorMode::Hover` allowing hover on disabled elements (`#205`), `LocatorMode::Keyboard` preserving text selection in `pressSequentially()` (`#188`), `locator.waitFor()` defaulting to `actionTimeout`/test timeout (`#189`), and `locator.boundingBox()` auto-waiting for visible non-zero layout (`#210`).
  - Full US-layout `key`/`code`/`virtualKeyCode` dispatch in `type_text` (`#197`) and macOS `Input.dispatchKeyEvent` editing commands with Ctrl/Meta text suppression (`#184`).
  - Exclude `<head>`/`<template>`/`<title>` from `getByText()` (`#181`), match direct root text in chained `getByText()` (`#212`), support `<label>`-associated checkbox fallback in `__prIsChecked` (`#183`), coerce numeric strings in `locator.nth()` (`#176`), retain synchronous matchers on `expect(locator)`/`expect(page)` (`#177`), surface spec load errors in `playright test --list` (`#179`), preserve multi-line `pageerror` messages up to 4096 chars (`#215`), and prevent cascading `afterAll` errors from crashing workers when `beforeAll` already failed (`#219`).
- **Concurrent Runner Startup (`#185`, PR `#194`)**: make `PLAYRIGHT_RUNTIME_DIR` SDK symlink and Bun preload setup atomic via unique temp files + `rename`, eliminating `EEXIST` races when launching concurrent `playright test` processes.
- **Node.js `build.mjs` Fallback & Migration Hygiene (`#253`, `#259`)**: recursively walk nested `packages/test/src/` subdirectories (such as `src/audits/*.ts`) in `compileViaNodeStrip()` and clean nested `.js` files/empty dirs in `packages/test/scripts/build.mjs`, and remove the stale `context.tracing.` unsupported warning from `crates/playright-cli/src/init_cmd.rs`.

## [1.4.0] - 2026-12-15

### Added
- **Turnkey CI & PR Summary Generator (`playright ci-summary`)**: offline command (no daemon required) aggregating `results.json`, `playright-audit.json` (plus symlink-safe, directory-contained per-test audit attachments), `.playright-visual.json`, `.playright-heal.json`, and optional `--base <dir>` regression diff (`compare_cmd::compare_runs`) into terminal, `--json`, PR-ready `--markdown`, atomic `0o600` symlink-safe `--out`, and `$GITHUB_STEP_SUMMARY` (`--step-summary` with `O_NOFOLLOW` + symlink rejection), with full secret redaction and `--fail-on-regression` CI gating (#166).
- **Composite GitHub Action `action.yml` v2**: adds first-class `audit`, `impacted`, `base-ref`, `mock`, `matrix`, `quarantine`, and `step-summary` inputs bound via collision-free `PLAYRIGHT_ACTION_*` env vars (zero `${{ ... }}` interpolation inside `run:` blocks) (#166).

### Changed
- **Agent Skill `skills/playright/SKILL.md` v1.4 & Docs Sync**: updated installed agent skill to cover `v0.6–v1.4` workflows, and synced `README.md` (below L186), `docs/site/cli-and-reporters.md`, `ARCHITECTURE.md` §7.12, and `PROJECT-MAP.md` (#166).

## [1.3.0] - 2026-12-15

### Added
- **MCP v2 — 23 Agent-Native Tools (`playright mcp`)**: expands the built-in stdio MCP server from 17 to 23 tools with `browser_batch` (up to 32 `BatchStep` actions in one daemon round-trip), `browser_audit` (opaque-origin-safe `a11y`/`perf`/`security`/`all` passive probe), `browser_export_test` (turn an interactive MCP session into a clean `@crewkit/playright` `.spec.ts`), `browser_ai_prompt` (redacted Markdown session diagnostic bundle), `browser_session_pin` (`Command::SetPinned`), and `browser_wait_for` (`text`/`selector`/`url`/`ms`, bounded `1..=30_000`) (#164).
- **MCP security hardening**: enforces strict `http://`/`https://` URL validation (`validate_http_url`) on `browser_navigate`, `browser_tab_new`, and `browser_batch` `open`/`navigate` steps, and redacts secrets across `browser_audit`, `browser_export_test`, and `browser_ai_prompt` via `redact_ai_prompt_secrets` (#164).

### Changed
- **Docs sync**: updated `README.md` (below L186), `docs/site/agent-workflows.md`, `ARCHITECTURE.md` §7.1, and `PROJECT-MAP.md`.

## [1.2.0] - 2026-12-15

### Added
- **Mission Control v2 (`playright watch`)**: live interactive session takeover with URL navigation bar (`POST /api/navigate`, strict `http://`/`https://` validation), keyboard Press quick-bar (`POST /api/press`), live Pin/Unpin (`POST /api/pin`, `POST /api/unpin`), synchronized secret-redacted `Refs` / `Console` / `Network` / `Export Spec` inspector tabs (`GET /api/console`, `GET /api/network`), and 1-click **Copy Spec** (`POST /api/export-test`) alongside **Copy Prompt for AI** (#162).
- **Defense-in-depth hardening & E2E coverage**: strict `Content-Security-Policy` (`frame-ancestors 'none'`) + `X-Frame-Options: DENY` on `/`, loopback `Host` DNS-rebinding `403` guard, `401`/`403` token auth, same-origin `Origin`/`Content-Type` checks on all POST routes, 100% zero-`innerHTML` safe DOM APIs, and live end-to-end integration tests (`crates/playright-cli/tests/watch_mission_control.rs`) (#162).

### Changed
- **Docs sync**: documented Mission Control v2 in `README.md` (below L186), `docs/site/agent-workflows.md`, `ARCHITECTURE.md` §7.11, and `PROJECT-MAP.md`.

## [1.1.0] - 2026-12-15

### Added
- **Unified Regression Diff Engine (`playright compare <base> <head>`)**: compares two PlayRight test result directories or `results.json` files offline (without starting `playrightd`) across status regressions/fixes, flaky transitions (`--ignore-flaky`), duration regressions (`--duration-threshold-pct`, `--min-duration-delta-ms`), WCAG a11y new/resolved violations, passive security findings, Core Web Vitals performance regressions (`--perf-threshold-pct`, CLS `+0.05`), and visual diffs (`.playright-visual.json`). Supports terminal output, `--json`, PR-ready `--markdown`, atomic `0600` symlink-rejected `--out <path>`, defense-in-depth secret redaction, and CI gating via `--fail-on-regression` (#160).

### Changed
- **CLI stack footprint reduction (`crates/playright-cli/src/main.rs`)**: boxed `Subcommands::Test` and `Subcommands::Compare` to reduce `Subcommands` enum size and prevent debug-build stack overflows during CLI parsing.
- **Docs sync**: documented `playright compare` in `README.md` (below L186), `docs/site/cli-and-reporters.md`, `ARCHITECTURE.md` §7.10, and `PROJECT-MAP.md`.

## [1.0.1] - 2026-12-15

### Security & Fixed
- **Mock Vault secret redaction (`packages/test/src/mock-vault.ts`)**: redacts request bodies before 2 KiB `bodyPreview` slicing and adds JSON key-value fallback regexes (`INLINE_JSON_SECRET_KV_RE`, `INLINE_JSON_SECRET_NUM_RE`) so >2 KiB or malformed JSON payloads never persist plaintext credentials (#158).
- **Autonomous Explore hardening (`crates/playright-cli/src/explore_cmd.rs`)**: wraps `window.localStorage`/`window.sessionStorage` access in thunks inside `try` so opaque origins (`about:blank`, `data:`, sandboxed CSP) never crash `--audit` probes; hardens `write_file_0600` against symlinks and TOCTOU races using `symlink_metadata` + atomic `OpenOptions::create_new(true).mode(0o600)` + `rename`; and adds strict `<meta http-equiv="Content-Security-Policy">` to static HTML reports (#158).
- **CLI validation (`crates/playright-cli/src/{main.rs,test_runner.rs}`)**: fails fast on `playright test --engine both` with an actionable hint (`--matrix` or config `projects`), rejects empty/whitespace `--audit=""`, and rejects unsupported `--quarantine`/`--last-failed`/`--only-changed`/`--shard` flags when combined with `--ui` (#158).
- **Mission Control & Tracing hardening (`crates/playright-cli/src/watch.rs`, `packages/test/src/tracing.ts`)**: adds loopback `Host` header DNS-rebinding guard (`403`) in `watch.rs`, migrates all remaining `innerHTML` sites in `WATCH_HTML` to safe DOM APIs (100% zero-`innerHTML` across all three PlayRight web UIs), writes `trace.zip` with `0o600` permissions, and adds `whsec_` and PEM private-key capture-time redaction (#158).

## [1.0.0] - 2026-12-15

### Added
- **PlayRight 1.0.0 General Availability**: verified across 510/510 dual-engine workspace tests (Chromium CDP + native macOS `WKWebView`), 0 Clippy warnings (`-D warnings`), 0 strict TypeScript declaration errors (`tsc --noEmit --strict`), and 22/22 parallel-agent benchmark tests (#156).

### Fixed
- **Strict `@crewkit/playright` `.d.ts` parity**: exported `BrowserChannel`, `ProxySettings`, `LaunchOptions`, and `BrowserTracingOptions` in `packages/test/dist/index.d.ts`, and replaced Node/ES2015-dependent `Buffer`/`Map` references with portable `BinaryBuffer`/`PropertyMap` so bare `tsc --noEmit --strict` passes with 0 errors without `@types/node` or `--lib` (#156).
- **Reliability & Dual-Engine Parity**:
  - Fixed `JSHandle.evaluate` fallback IIFE invocation in `packages/test/src/handles.ts` (resolving `console_message_args_and_location` and `page_wait_for_function` failures).
  - Serialized `set_file_chooser_interception` toggles in both SDK (`packages/test/src/page.ts` via `fileChooserToggleChain`) and CDP (`crates/playright-cdp/src/engine.rs` via per-page `file_chooser_op_lock`), and eliminated orphaned `poll_file_chooser` event loss on listener re-registration (`filechooser_and_page_apis`).
  - Expanded `context_emulation` acceptance tests to exercise real WebKit macOS 14+ `context.setOffline()` and `use.httpCredentials` via `playright-test.localhost` loopback proxy routing.

### Changed
- **Documentation Sync**: updated `README.md` (below L186), `PROJECT-CONTEXT.md`, and `PROJECT-MAP.md` for `v0.8.0`–`v1.0.0` parity.

## [0.9.0] - 2026-12-15

### Added
- **Live Time-Travel Debugger & 1-Click Redacted "Copy Prompt for AI" (`playright show-trace`, `playright watch`, `@crewkit/playright`)**: enriches v7 trace events (`tracing.ts`) with optional backward-compatible locator bounding boxes, DOM snippets, ARIA snapshots, and capture-time secret redaction; upgrades `playright show-trace` with a smooth frame-by-frame scrubber (`←`/`→`/`Space`, `0.5x`/`1x`/`2x`), locator highlight overlay, synchronized DOM/ARIA/Console/Network/AI Prompt tabs, loopback `Host` DNS-rebinding guard, and 1-click **"Copy Prompt for AI"** (`GET /api/ai-prompt` in `show-trace` and token-authenticated `watch`) with defense-in-depth secret redaction across URLs, headers, cookies, JWTs, Bearer/Basic tokens, vendor API keys, PEM keys, and password fields (#152, PR #153).
- **Autonomous QA Upgrades (`playright explore` & `playright generate --llm`)**:
  - `playright explore --audit <a11y,perf,security|all> --engines <chromium,webkit|both> --capture-bugs`: runs passive a11y/perf/security checks per crawled page, replays discovered routes across engines with graceful non-macOS WebKit/iOS skip to compute NTSC YIQ perceptual visual drift, and captures `0600` redacted WebP bug screenshots under `<out-dir>/bugs/` linked safely in XSS-safe zero-`innerHTML` `index.html` (#154).
  - `playright generate --llm [--llm-model <model>]`: opt-in LLM-assisted step planning supporting Anthropic (`ANTHROPIC_API_KEY`), OpenAI (`OPENAI_API_KEY`), and Ollama/OpenAI-compatible (`PLAYRIGHT_LLM_BASE_URL`) endpoints with live ARIA context capture, strict `http://`/`https://` URL validation, `0600` `-K` config transport (zero keys in `argv`), 30s timeout, 512 KiB response cap, and an 8-action allowlist preventing prompt-injection/code-execution while keeping the deterministic EN/FR parser as default (#154).

### Changed
- **Architecture & Docs Site Sync (`ARCHITECTURE.md` §7 & `docs/site/`)**: added Post-Phase 3 subsystem architecture contracts (`v0.4.0`–`v0.9.0`) and synced `docs/site/` CLI, SDK, agent workflow, and platform guides to full `v0.9.0` parity.

## [0.8.0] - 2026-12-15

### Added
- **Cross-Viewport & Theme Matrix (`playright test --matrix[=<spec>]`)**: runs specs across a Cartesian matrix of viewports (`desktop`, `tablet`, `mobile`, or custom `<W>x<H>`), color schemes (`light`, `dark`, `no-preference`), and browser engines (`chromium`, `webkit`, `ios-safari`) on the warm `playrightd` daemon (default: `desktop,mobile x light,dark x chromium,webkit`), with graceful WebKit/iOS skip on non-macOS, dependency-only setup preservation, and a 64-cell safety cap (#150).
- **SDK Matrix Propagation (`@crewkit/playright`)**: exposes `MatrixCellInfo` on `WorkerInfo` and `TestInfo`, exports `PLAYRIGHT_MATRIX_{CELL,VIEWPORT,THEME,ENGINE}` env vars, merges cell viewport/mobile/touch/DPR/colorScheme/engine overrides per worker, and generates collision-free, traversal-safe matrix screenshot baselines (#150).
- **Unified Matrix Comparison Grid (`playright review`)**: extends `.playright-visual.json` and `playright review --json` with backward-compatible `matrix` / `snapshot_name` / `matrix_groups` metadata and adds a CSP-hardened, zero-`innerHTML` `[5] Matrix Grid` mode in `playright review` displaying viewport × theme × engine variants side-by-side with dimension filters, keyboard shortcuts (`a`/`r`/`u`/`j`/`k`/`1-5`/`c`), and fail-closed scoped `Accept All` (#150).

### Changed
- **Security Policy (`SECURITY.md`)**: updated supported versions table to a rolling latest minor release policy (`Latest minor release (currently 0.7.x)` / rolling minor) (#149).

## [0.7.0] - 2026-12-15

### Added
- **Smart Test Selection (`playright test --impacted [--base <ref>] [--impact-map <path>]`)**: selects only specs affected by a git diff using a 4-layer impact engine (`crates/playright-cli/src/impact.rs`): direct spec changes, transitive static ES/CJS import graph (`.ts/.tsx/.js/.jsx/.mjs/.cjs` + `/index.*` with cycle guard), route-to-source mapping backed by passive `visitedRoutes` tracking in `.playright/impact-map.json` (`flock` + `O_NOFOLLOW` + `0600` permissions), and a global config/lockfile safety net (`playright.config.*`, `package.json`, lockfiles, `tsconfig.json`) that falls back to running the full suite. Includes git `-z`/option-injection protection.
- **Deterministic Network Mock Vault (`playright test --mock=record|replay|auto|off`, `use.mock`, `playright mock`)**: records API traffic per test into atomic `0600` `.playright/mocks/<slug>-<hash8>.mock.json` vaults (`packages/test/src/mock-vault.ts`) with canonical request matching (normalizing UUIDs, timestamps, and dynamic localhost ports) and FIFO replay, plus full secret redaction across URLs, headers, JSON bodies, and form-urlencoded payloads. Adds `playright mock <list|inspect|verify|clean> [--mock-dir <path>] [--json]` (`crates/playright-cli/src/mock_cmd.rs`) with an automated secret-leak scanner (`verify`) that exits non-zero on any unredacted credential finding.

## [0.6.2] - 2026-12-15

### Added
- **Autonomous Exploratory Bug Hunter (`playright explore <url>`)**: performs a same-origin BFS crawl on the warm `playrightd` daemon with configurable `--max-pages` (1..=200), `--max-depth` (0..=10), `--include`/`--exclude` globs, `--as <profile>` Auth Vault injection, and a percent-decode-aware destructive-URL guard (`--allow-destructive` opt-in). Detects `console.error`/uncaught exceptions, HTTP >= 400 network failures, broken images, horizontal overflow (`clientWidth`), and accessibility basics; redacts userinfo/query/fragment/embedded URL secrets; writes `report.json` + self-contained XSS-safe `index.html` (`--out-dir`); and optionally emits a deterministic `@crewkit/playright` smoke `.spec.ts` suite (`--emit-tests`, safe JSON-escaped string literals).
- **Deterministic Test-from-a-Sentence (`playright generate "<prompt>"`)**: compiles natural-language user journeys (EN/FR) into structured browser steps, validates all URLs strictly to `http://`/`https://`, verifies every step live on `playrightd` using semantic `LocatorAction` chains matching the generated spec (or previews without executing via `--plan-only`), emits clean zero-AI-runtime `@crewkit/playright` TypeScript with regex-escaped URL matchers, and optionally runs `playright test <output>` via `--verify` to prove deterministic execution.

## [0.6.1] - 2026-12-15

### Added
- **Flake History, Scoring & Quarantine (`playright flakes` & `playright test --quarantine`)**: automatically records every test run into a `flock`-protected, `0600` atomic `.playright/history.jsonl` (rotated to 200 runs, scoped per `[project/engine]` test ID with `--repeat-each` aggregation). Computes weighted flake scores (0–100), identifies the first-flaky git commit (`first_flaky_sha`), flags recovered quarantined tests (`READY TO UNQUARANTINE` after 5 clean passes), and manages `.playright/quarantine.json` via `playright flakes [report|quarantine|unquarantine|list-quarantine|reset] [--limit N] [--all] [--json]`. Under `playright test --quarantine`, quarantined tests still run and record history while their failures/flakes do not fail the project, trigger `--max-failures`/`--fail-fast`, or return a non-zero exit code.
- **Instant Watch-on-Save (`playright test --watch`)**: zero-dependency file watcher keeping `playrightd` warm and re-running changed `.spec.*`/`.test.*` files on save (or the full suite when source files change or are deleted), with `spawn_blocking` mtime polling, 150ms debounce, responsive `Ctrl+C` during runs, automatic `outputDir`/artifact exclusion to prevent re-run loops, and HTML report auto-open suppression.

## [0.6.0] - 2026-12-15

### Added
- **Built-in Quality Gates (`toPassAccessibilityAudit`, `toMeetPerformanceBudget`, `toPassSecurityAudit`, `--audit`)**: adds zero-dependency dual-engine (Chromium + macOS WebKit) production quality gates directly inside `@crewkit/playright` and `playright test`:
  - **`expect(page | locator).toPassAccessibilityAudit(options?)`**: 16 deterministic WCAG 2.1 Level A/AA/AAA rules (`html-has-lang`, `document-title`, `image-alt`, `button-name`, `link-name`, `label`, `aria-valid-attr`, `aria-valid-role`, `aria-hidden-focus`, `duplicate-id-active`, `heading-order`, `landmark-one-main`, `tabindex-positive`, `frame-title`, `meta-viewport-scalable`, `color-contrast` with CSS Color 4 canvas sRGB + WCAG 2.1 luminance + alpha/opacity blending), full open Shadow DOM traversal, strict-CSP safe execution, and `standard`/`minImpact`/`include`/`exclude`/`disableRules`/`maxViolations` options.
  - **`expect(page).toMeetPerformanceBudget(budget)`**: real Navigation Timing L2, Paint Timing, buffered LCP, Core Web Vitals session-window CLS (1s/5s), transfer/script bytes, request count, and optional JS heap budgets (returns `null` for unsupported engine metrics rather than falsely reporting `0`).
  - **`expect(page).toPassSecurityAudit(options?)`**: 8 passive security & privacy checks (`secret-in-storage` safe on opaque origins, `secret-in-url` covering query & OAuth hash fragments, `mixed-content`, URL-scoped `insecure-cookie` with double-submit CSRF exemption, `unsafe-target-blank`, `inline-event-handlers`, `password-over-http`, `unapproved-third-party`) with full URL secret redaction across logs and JSON reports.
  - **Automatic `--audit=<a11y,perf,security|all>` CLI flag & `use.audit` config**: fail-fast gate validation, 15s bounded post-test execution on navigated pages, `0o600` retention-tracked `playright-audit.json` attachment, and `mode: 'fail' | 'warn'`.

## [0.5.1] - 2026-12-15

### Added
- **Interactive Visual Review UI (`playright review`)**: adds a zero-dependency local web studio to inspect, accept, reject, and undo `toHaveScreenshot` / `toMatchScreenshot` visual diffs instead of running `-u` blindly. Test runs with visual diffs atomically write `test-results/.playright-visual.json` (with URL secret redaction, flaky-pass retry exclusion, stale manifest cleanup on clean runs, and pixel diff metrics via `image`) and print a stderr hint; `playright review [path] [--host] [--port] [--no-open] [--json]` loads `.playright-visual.json` or `results.json` without starting `playrightd`, exposes an agent-friendly `--json` mode, and serves a CSP-hardened, zero-`innerHTML` 4-mode UI (Side-by-Side `[1]`, draggable pointer-capture Swipe `[2]`, Onion Skin `[3]`, Diff `[4]`, checkerboard `[C]`, `Fit`/`100%`/`200%` zoom, dark/light toggle, project/status/search filters, keyboard shortcuts `a`/`r`/`u`/`j`/`k`, and `Accept All Pending`) with atomic baseline backups (`test-results/.playright-visual-backups/`) for full Undo (including deleting newly created baselines), CSRF `Origin`/`Sec-Fetch-Site` checks, `Host` DNS-rebinding guard, and strict workspace/backup symlink containment (#136).

## [0.5.0] - 2026-12-15

### Added
- **Authenticated remote TCP daemon & SSH port-forward helper**: `playright daemon start|run --listen <host:port>` (plus `PLAYRIGHT_DAEMON_LISTEN` / `PLAYRIGHT_DAEMON_TOKEN`) serves the length-prefixed MessagePack/JSON RPC protocol over TCP with mandatory 256-bit hex bearer authentication (`0600` `O_NOFOLLOW` `runtime_dir/remote.token`), constant-time SHA-256 `ct_eq` verification, a 5s auth timeout, a 128-connection cap, and a loopback-only bind guard (`--allow-remote-bind` required for non-loopback addresses). All CLI commands and `@crewkit/playright` SDK workers support `--remote tcp://<host>:<port>` / `PLAYRIGHT_REMOTE` + `--remote-token-file` / `PLAYRIGHT_REMOTE_TOKEN` without auto-spawning a local daemon, and `playright daemon connect ssh://user@host[:port]` opens an argv-only local SSH tunnel without exposing firewall ports (#133).
- **macOS iOS Simulator Safari support (`--engine ios-safari`)**: adds `playright ios <list|boot|shutdown|open|screenshot>` argv-only `xcrun simctl` device management (with strict target/URL/path validation and bounded timeouts), `EngineKind::IosSafari` (`ios` alias) across CLI/MCP/watch/UI/SDK (`EngineName = 'chromium' | 'webkit' | 'ios-safari'`), `IosSafariDriver` pairing `simctl` lifecycle + Mobile Safari `openurl` sync + optional Simulator screenshots with `WKWebView` iOS emulation (viewport, DPR, UA, touch, safe-area), isolated per-instance WebKit helper socket/SHM paths, and zero-warning `UnsupportedByEngine` stubs on Linux (#134).

## [0.4.0] - 2026-12-14

### Added
- **Self-healing locators & `playright fix`**: ranks ARIA/DOM near-matches (role+name, `data-testid`, text/label/placeholder, chained locator prefixes) into confidence-scored healing suggestions in `terminal`/`list`/`agent`/`json` failure outputs and persists them to `test-results/.playright-heal.json`; adds `playright fix [path] [--apply] [--dry-run] [--min-confidence <0.0..1.0>] [--json]` with unified diff preview, workspace-contained non-symlink validation, quote-preserving line-verified atomic patching, and URL secret redaction (#129).
- **Evidence-backed flake diagnosis across all reporters**: classifies failed and flaky-on-retry tests into 8 actionable categories (`network`, `late-navigation`, `animation-or-stability`, `locator-drift`, `console-runtime-error`, `timeout-race`, `assertion-race`, `unknown`) with confidence scores, redacted telemetry/error evidence, and suggestions across `json`, `agent`, `list`, `terminal`, `html`, and `merge-reports` (#130).
- **Built-in multi-session / multi-tab `playright mcp` stdio server**: zero-dep JSON-RPC 2.0 MCP server (`2025-03-26` / `2024-11-05`) backed by a single shared `playrightd` exposing 17 tools (`browser_session_{create,list,close}`, `browser_tab_{new,list,select,close}`, and `browser_{navigate,snapshot,click,fill,type,press,evaluate,screenshot,console,network}`) with bounded 4 MiB stdin framing, 32-session / 16-tabs-per-session caps, and clean EOF session teardown (#131).
- **Static Playwright migration compatibility scanner (`playright migrate --report`)**: read-only static repository audit reporting compatibility score, supported vs. unsupported Playwright APIs, and migration guidance without starting `playrightd` (#124).
- **Official composite GitHub Action (`action.yml`)**: turnkey GitHub Actions setup for installing PlayRight and running suites in CI (#125).
- **Reproducible release benchmark harness (`scripts/benchmark-release.mjs`)**: automated benchmark runner comparing cold/warm execution and memory footprint across releases (#126).
- **Structured documentation site (`docs/site/`)**: zero-dependency static documentation site and builder covering architecture, CLI, SDK, and migration guides (#127).

## [0.3.17] - 2026-12-14

### Fixed
- **Drop-in `@playwright/test` resolution under Bun**: inject a Bun `--preload` (`Bun.plugin` `build.module`) hook so `@playwright/test`, `@playright/test`, and `@crewkit/playright` resolve to PlayRight's SDK before any local `node_modules/@playwright/test` installed in the repository.
- **WebKit nested iframe `parentFrame()`**: track `parentDocId`/`parentUrl` in `frameTrackerScript` and resolve real parent frame IDs in `swift/playright-webkit/main.swift` so depth ≥ 2 nested iframes report their true parent frame instead of `"main"`.

## [0.3.16] - 2026-12-14

### Added
- **Full `JSHandle`, `ElementHandle` & selector APIs**: added dual-engine remote `JSHandle` and `ElementHandle` lifecycle across Chromium (CDP) and WebKit (per-page unguessable non-configurable registry, 2048-handle cap, automatic cleanup on navigation/dispose), direct & nested handle-argument marshaling in `evaluate` / `evaluateHandle`, `page.$` / `$$` / `$eval` / `$$eval` / `waitForSelector`, `frame.*` equivalents, `locator.elementHandle(s)` / `evaluateHandle` (with OOPIF `FrameLocator` resolution), and subframe-aware `ElementHandle` bounding boxes/actions (#32).
- **Playwright-compatible tracing & `playright show-trace`**: added `use.trace` (`'off'` | `'on'` | `'retain-on-failure'` | `'on-first-retry'` | `'on-all-retries'` | `'retain-on-first-failure'` | `{ mode, screenshots, snapshots, sources }`), `context.tracing` (`start`, `startChunk`, `stopChunk`, `stop`, `group`, `groupEnd`), Playwright Trace Viewer v7 `.zip` archives with secret redaction and bounded resource/frame caps, and the built-in local `playright show-trace` viewer with pure-Rust ZIP/RFC 1951 DEFLATE decompression and sandboxed `/resources/*` CSP (#65).
- **Browser launch options, channels, browser CDP session & Chrome tracing**: added `use.channel` (10 macOS/Linux Chromium channels), `use.launchOptions` (`args`, `ignoreDefaultArgs`, `devtools`, `env`, `proxy`, `slowMo`, `timeout`, `executablePath`), `browser.newBrowserCDPSession()`, and `browser.startTracing()` / `stopTracing()` on Chromium with bounded buffers and WebKit `UnsupportedByEngine` rejection (#56).
- **UI Mode, `--debug`, `codegen` & `page.pause()`**: added `playright test --ui` local HTTP dashboard (CSRF-guarded, flag-injection-safe, graceful Ctrl+C child cleanup), `playright test --debug` (`workers=1`, `timeout=0`, `PWDEBUG=1`, headed), `playright codegen`, and interactive `page.pause()` with live stderr forwarding (#74).
- **Realistic E2E benchmark suite & snapshot bench split**: committed the clean `trials/realistic-suite/` benchmark app & spec suite with `playwright.config.*` / `@playwright/test` runner fallback (`make test-realistic`) (#89), and split the strict 35ms Retina WebKit snapshot budget into `#[ignore]` `test_retina_snapshot_strict_35ms_budget` (`make bench-snapshot`) while keeping CI/niced/debug acceptance ceilings reliable (#111).

## [0.3.15] - 2026-12-14

### Added
- **WebKit native proxy network layer**: added a per-context authenticated loopback HTTP/1.1+CONNECT+WebSocket proxy via `WKWebsiteDataStore.proxyConfigurations` on macOS 14+, intercepting images, stylesheets, scripts, `<form>` POSTs, `sendBeacon`, `EventSource`, workers, subframes, and navigations below JavaScript without leaking `extraHTTPHeaders` or `httpCredentials`, with support for `context.setOffline()` and seamless fallback to the JS wrapper for bare loopback hosts, `https://` `fetch`/`XHR`, and macOS < 14 (#77).
- **HAR routing & recording**: added `page.routeFromHAR()`, `context.routeFromHAR()`, `browser.newContext({ recordHar })`, and `use.recordHar` with zero-dependency `.har` and `.zip` replay/recording (CRC32 + zip-slip + decompression caps), `update: true`, `notFound: 'abort' | 'fallback'`, `url`/`urlFilter`, `mode`, `content`, query/POST-body/header matching, sequential replay, and redirect cycle protection (#53).
- **WebSocket interception**: added `page.routeWebSocket()` and `context.routeWebSocket()` across Chromium and WebKit with `send()`, `close()`, `onMessage()`, `onClose()`, `connectToServer()` bidirectional modification/auto-forwarding, LIFO priority, binary `Buffer`/`ArrayBuffer` frames, and a pure-Node RFC 6455 `net`/`tls` upstream client (#54).
- **Video recording**: added `use.video` (`'off'` | `'on'` | `'retain-on-failure'` | `'on-first-retry'` | `'on-all-retries'` | `{ mode, size }`), `browser.newContext({ recordVideo })`, and `page.video()` (`path()`, `saveAs()`, `delete()`) across Chromium (CDP screencast) and WebKit (periodic snapshot capture), with `ffmpeg` VP8 `.webm` encoding, zero-dependency pure-Rust EBML/WebM fallback, and inline `<video>` attachments in the HTML reporter (#66).

## [0.3.14] - 2026-12-14

### Added
- **Host function exposure**: added `page.exposeFunction()`, `page.exposeBinding()`, `context.exposeFunction()`, and `context.exposeBinding()` across Chromium (including OOPIFs) and WebKit, with `{ handle: true }`, `{ context, page, frame }` source, concurrent calls, error propagation, and child/popup propagation (#36).
- **Cross-origin iframes & live frame lifecycle**: added live `page.on('frameattached' | 'framenavigated' | 'framedetached')` (#45) and cross-origin iframe discovery + frame actions (`frame.evaluate()`, `frame.goto()`, `frame.waitForLoadState()`, `frame.content()`, `frame.title()`, `parentFrame()`, `childFrames()`, `isDetached()`) via CDP OOPIF targets on Chromium and isolated-world `WKFrameInfo` tracking on WebKit (#52).
- **Console message args & location**: populated `ConsoleMessage.args()` (`JSHandle[]`) and `ConsoleMessage.location()` (0-based line/column) on both Chromium and WebKit (#47).
- **Self-contained HTML reporter & `playright show-report`**: added the `html` reporter (`outputFolder`/`PLAYWRIGHT_HTML_REPORT`, `open`/`PLAYWRIGHT_HTML_OPEN`, `host`/`port`, XSS-safe embedded report, copied `data/` attachments) and `playright show-report` local HTTP server with path-traversal protection and sandboxed `/data/*` CSP (#67).
- **Script-disabled contexts (`javaScriptEnabled: false`)**: implemented `use.javaScriptEnabled: false` and `browser.newContext({ javaScriptEnabled: false })` on Chromium (`Emulation.setScriptExecutionDisabled` + OOPIF propagation) and WebKit (`WKWebpagePreferences.allowsContentJavaScript = false`) with Rust-side polling fallbacks for DOM/locator assertions (#73).

### Fixed
- **Per-test parallel scheduling (`fullyParallel`)**: `fullyParallel: true`, `test.describe.parallel()`, and `test.describe.configure({ mode: 'parallel' })` now schedule individual tests within a single spec file concurrently across available workers while preserving `describe.serial`, declaration order, retries, `--shard`, and `--repeat-each` (#116).
- **`--list` dependency closure agreement**: `playright test --list --grep-invert` now uses the same `resolve_dependency_closure()` logic as test execution so listed tests always match what runs for dependency projects (#117).

## [0.3.13] - 2026-12-14

### Added
- **Locator helpers & actions**: added `locator.allTextContents()`, `locator.allInnerTexts()`, `locator.innerHTML()` (#30), plus `locator.blur()`, `locator.tap()`, `locator.selectText()`, and `locator.highlight()` (#31) across Chromium and WebKit.
- **Page script/style injection, timeouts & lifecycle APIs**: added `page.addScriptTag()`, `page.addStyleTag()` (#35), `page.setDefaultTimeout()`, `page.setDefaultNavigationTimeout()` (#37), `filechooser` event + `FileChooser` API (#44), and `page.bringToFront()`, `page.opener()`, `page.workers()`, `context.serviceWorkers()`, and `Worker` API (#51).
- **Context emulation, storage & events**: added `context.setOffline()`, `setGeolocation()`, `setExtraHTTPHeaders()`, plus `use.offline`, `use.geolocation`, `use.userAgent`, `use.isMobile`, `use.hasTouch`, and `use.httpCredentials` (#38); `context.on(...)` events (#46); `page.addLocatorHandler()` / `removeLocatorHandler()` (#48); and IndexedDB support in `context.storageState({ indexedDB: true })` (#55).
- **Screenshot options**: added `type` (`'png'` | `'jpeg'`), `quality`, `clip`, `omitBackground`, `mask`, `maskColor`, `animations`, `caret`, and `scale` to `page.screenshot()` and `locator.screenshot()` (#49).
- **Web-first, ARIA & `.aria.yml` snapshot assertions**: added `expect(locator).toHaveJSProperty()`, `toHaveRole()`, WAI-ARIA 1.2 `toHaveAccessibleErrorMessage()` (#57), and full YAML 1.2 + `.aria.yml` snapshot file support for `toMatchAriaSnapshot()` (#60).
- **Blob reporter, offline merging & config parity**: added Playwright-compatible `blob` reporter and offline `playright merge-reports <blob-dir>` (#69), plus `captureGitInfo`, `metadata`, `snapshotPathTemplate`, `preserveOutput`, and `tsconfig` config options (#71).
- **WebKit emulation & locale parity**: added `contrast` (`'more'` | `'no-preference'` | `null`) to `page.emulateMedia()` (#76); full `emulateMedia()` (`media`, `reducedMotion`, `forcedColors`, `contrast`) and `grantPermissions()` / `clearPermissions()` on WebKit (#78); and `Accept-Language`, `navigator.languages`, dedicated Web Workers, and `Intl` locale/timezone emulation on WebKit (#79).

### Fixed
- **Hibernation & WebKit reload `@N` ref recovery**: hardened `@N` ref rebinding across hibernation checkpoints and same-URL WebKit reloads using non-positional stable CSS anchors and isolated-world `WeakMap`/`WeakRef` node IDs without persisting secret values (#81).

## [0.3.12] - 2026-12-14

### Added
- **`page.setContent()`**: full Chromium and WebKit support with `waitUntil` (`commit`, `domcontentloaded`, `load`, `networkidle`, `smart`) and `timeout` options (#33).
- **`page.waitForFunction()`**: full Chromium and WebKit support with `'raf'` and interval polling modes, serializable argument passing, and `JSHandle`-compatible return value (#34).
- **Generic `expect` matchers**: added `toBeNaN()`, `toBeInstanceOf()`, `toHaveProperty()`, `toThrowError()`, and `toMatchSnapshot()` across `expect`, `.not`, `expect.soft`, and `expect.poll` (#59).
- **Playwright compatibility matrix**: added the `#playwright-compatibility` reference table in `README.md` (#88).

### Fixed
- **WebKit**: probe all matching shadow hosts in `WEBKIT_RESOLVE_TARGET_EL_JS` (`deepQueryAllBranch`); handle `"+"` and `"++"` key chords cleanly in `WebKitPageHost.keyPress`; correlate `request_id` consistently across `request_started`, `http_request`, `http_failure`, `request_failed`, and stored response bodies.
- **Test runner**: bound initial `lease_server` `read_frame` by `--global-timeout`, and scope project dependency closure per project when any project configures `grep` or `grepInvert`.

## [0.3.11] - 2026-12-14

### Added
- **Test sharding (`--shard=<x/y>`)**: balanced spec-file partitioning via CLI `--shard` and `shard` config, with dependency project closure, `--list` support, and empty-shard handling (#61).
- **Streaming `list` & enhanced `github` reporters**: real-time streaming `list` reporter (#68) plus GitHub Actions `::warning` (flaky) and `::notice` (slow, via `reportSlowTests`) annotations alongside `::error` (#70).
- **Composable test & matcher APIs**: `expect.extend()`, `mergeExpects()`, and `mergeTests()` / `test.mergeTests()` with diamond fixture deduplication and mixed option/fn override support (#58).
- **Locator waits & state checks**: `locator.waitFor({ state, timeout })` (#28) plus `locator.isHidden()`, `locator.isDisabled()`, and `locator.isEditable()` (#29).
- **PDF generation (`page.pdf()`)**: Chromium `Page.printToPDF` support with paper format, unit, margin, scale, header/footer, and `path` options; WebKit rejects explicitly with `UnsupportedByEngine` (#50).
- **Open-source community documentation**: added `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`, and `.github/` issue & PR templates (#87).

### Fixed
- **Request-start network events**: `page.on("request")` now fires immediately when requests start on both Chromium and WebKit via incremental `since_seq` telemetry polling and lazy `request.response()` resolution (#113).

### Security
- **Unguessable leased test session IDs & peer-PID isolation**: leased test sessions now use 128-bit CSPRNG `test-<32 hex>` IDs and enforce kernel `peer_cred().pid()` ownership across commands, child popups, and `close --all` (#112).

## [0.3.10] - 2026-12-14

### Added
- **Live resource monitor (`playright top`)**: terminal and JSON (`--once`, `--json`, `--json --watch`) views of daemon, browser, runner, worker, session, and web-server CPU/RSS usage (#95).
- **Disk retention & garbage collection (`playright gc`)**: bounded disk usage for recorded artifacts and `--dry-run` / `--json` reclamation (#93).
- **Shared daemon worker budget**: daemon-wide worker cap (`[daemon] max_workers` / `PLAYRIGHT_MAX_WORKERS`) with arrival-order queuing across concurrent test runs (#94).
- **Daemon-managed shared web servers**: port-`0` dynamic allocation, per-worktree sharing, idle warm retention (`max_web_servers`, `web_server_idle_secs`), and arrival-order queueing (#96).
- **Test runner CLI flags**: `--timeout`, `--output`, `--headed` (#64), `--max-failures` / `-x`, `--global-timeout` (#62), and `--grep-invert`, `--list`, `--pass-with-no-tests`, `--fail-on-flaky-tests`, `--last-failed`, `--only-changed` (#63).
- **Playwright API additions**: `use.ignoreHTTPSErrors` across Chromium, WebKit, and `request` (#39); `use.testIdAttribute` and `selectors.setTestIdAttribute` (#40); `keyboard.down()`, `keyboard.up()`, and `keyboard.insertText()` (#41); `mouse.dblclick()` (#42); `page.on("request" | "response" | "requestfinished" | "requestfailed")` (#43).

### Fixed
- **Process reaper**: detached reaper cleans up browser and helper child processes if a runner or daemon is forcefully killed (#92).
- **Synchronous loop watchdog**: test timeouts now terminate synchronous infinite loops in worker code (#72).
- **Chromium**: keep Chromium off the OS keychain and password store (#110); derive vendor brand and `platformVersion` accurately in client hints (#84); share held modifier state across keyboard and mouse (#41); eliminate cold-launch and popup lease hangs (#107).
- **WebKit**: return full failed (`>= 400`) response bodies and enforce in-flight body memory budgets (#80); harden smart settle around pending input, follow-up navigations, and closed pages (#99); retry `check`/`uncheck` across re-renders (#104); stabilize `setInputFiles` file-panel replacement and clearing (#109).
- **Daemon & security**: transparent engine crash recovery guarded by monotonic epochs (#105); refuse stale pre-batch refs after post-open redirects (#83); redact Shadow DOM secrets and refine URL credential extraction in exported tests (#82).

## [0.3.9] - 2026-12-11

### Changed
- **Headless Chromium defaults to `chrome-headless-shell`** (#102, #103): headless daemons download and verify the release-pinned `chrome-headless-shell` build (`160.0.8195.19`) once into `~/.playright/browsers` with per-platform SHA-256 verification. Set `PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1` to keep using a system Chrome/Chromium install.
- **Parallel-agents benchmark harness**: added reproducible multi-agent benchmark harness (`bench/parallel-agents/`) and field-run fixes (#91, #100, #101).

### Security
- **Isolated archive extraction**: `playright install chromium` and `playright upgrade` run Python in isolated mode (`python3 -I`) from the extraction directory to prevent local `zipfile.py`/`tarfile.py` shadowing.

## [0.3.8] - 2026-12-11

### Added
- **Test repetition (`--repeat-each`)**: added `playright test --repeat-each <N>` and `repeatEach` config (top-level and per-project), with per-repetition output directories (`-repeatN`), `testInfo.repeatEachIndex`, and reporter support across list, agent, JSON, JUnit, and GitHub reporters (#25, #26).

### Fixed
- **Dependency project filtering**: `--grep` and `file:line` filters now only run dependency projects for projects that actually have selected tests, matching Playwright (#24, #26).

## [0.3.7] - 2026-12-11

### Fixed
- **Chromium keyboard context menu**: `keyboard.press('Shift+F10')` and `press('ContextMenu')` now fire `contextmenu`, with US-layout virtual key codes for `F1`–`F24` and `ContextMenu` (#21, #23).
- **Chromium `route.continue({ url })`**: `request.url()`, `response.url()`, and `waitForRequest`/`waitForResponse` now report the rewritten URL, including error responses and failed requests (#22, #23).
- **Click layout-shift retry**: clicks split by a layout shift between `mousedown` and `mouseup` are retried once at the element's new coordinates (#23).
- **WebKit `setInputFiles`**: increased wait timeout from ~0.5 s to 5 s before failing with `SettleTimeout` (#23).

## [0.3.6] - 2026-12-10

### Changed
- **Headless Chromium software rendering by default**: drops the ~250 MB GPU process in headless mode (15 sessions: 550 MB → 348.3 MB RSS). Re-enable with `PLAYRIGHT_CHROME_GPU=1` or `[engines.chromium] gpu = true`; headed browsers always keep the GPU (#20).
- **Playwright-compatible navigation waits**: test runner `goto`, `reload`, and history navigations now wait for `load`, and clicks wait only for the navigation they initiate. Opt back into smart settle per test/config with `use: { settleMode: 'smart' }` (#20).
- **Claude skill sync**: mirrors `SKILL.md` into `$CLAUDE_CONFIG_DIR/skills/playright` when `CLAUDE_CONFIG_DIR` is set (#20).

### Fixed
- **WebKit 204/205 navigation handling**: links returning HTTP 204 or 205 stay on the current page instead of triggering an empty download (#19).
- **Engine, runner, and SDK fixes**: resolved issues #4–#17 across Chromium, WebKit, and `@crewkit/playright` (#19, #20).

## [0.3.5] - 2026-12-09

### Added
- **Realistic suite Playwright parity**: expanded `page.route` / `unrouteAll`, `page.clock`, `context.grantPermissions`, and additional `expect` matchers validated against a realistic multi-file Playwright suite (#3).

### Fixed
- **SDK packaging & Node fallback**: ensured `dist/index.d.ts` has no `@types/node` dependency and verified Node-only `stripTypeScriptTypes` SDK builds (#3).
- **WebKit macOS 15 compatibility**: fixed `eval` results, plain mouse moves, and `check()`/`uncheck()` state waits on macOS 15 WebKit (#3).

## [0.3.4] - 2026-12-09

### Added
- **TodoMVC Playwright parity**: added `toMatchAriaSnapshot` and resolved Playwright parity gaps uncovered by migrating Playwright's 24-test TodoMVC suite (#2).

## [0.3.3] - 2026-12-09

### Added
- **Agent UX field hardening**: raw frame twins (`snap --raw`), improved stale-ref diagnostics, `wait <ms>`, secret redaction in CLI output and exported tests, Claude Code skill sync, and SDK parity updates (#1).

## [0.3.2] - 2026-12-08

### Added
- **`@crewkit/playright` npm package & codemod**: migrated package scope to `@crewkit/playright` with `playright codemod` (`playwright-to-playright`) for specs, configs, `package.json`, CI workflows, and `.gitignore`.
- **Self-update (`playright upgrade`)**: SHA-256 verified upgrades for the CLI binary, WebKit helper, SDK, and skill.

### Fixed
- **Beton Phase 6.5 hardening**: pre-release reliability fixes across Chromium cold-launch disconnects, Linux sandbox detection, daemon handshake, and `@crewkit/playright`.

## [0.3.1] - 2026-12-08

### Added
- **Native npm distribution & full E2E CI**: packaged `@playright/test` (later `@crewkit/playright`) with platform binary resolution and end-to-end Linux + macOS CI workflows.

### Fixed
- **Multi-tab & installer hardening**: hardened multi-tab lease management, iframe handling, cookies, macOS 15 WebKit popup navigation across process swaps, and Rust 1.100 clippy/build compatibility.

## [0.3.0] - 2026-12-08

### Added
- **Initial public release**: single-binary Rust daemon and CLI (`playright` / `playrightd`) with shared Chromium CDP (`--remote-debugging-pipe`), native macOS Swift 6 `WKWebView` helper over POSIX shared memory, Set-of-Mark WebP Context Capsules, 1-turn `playright do` batching, HMR-aware Smart Settle, `0600` Auth Vault, embedded 12-tool MCP stdio server, `playright watch` Mission Control, `playright export-test` / `record`, `playright diff-engines`, and the TypeScript E2E test SDK.

[Unreleased]: https://github.com/karibew/Playright/compare/v0.3.13...HEAD
[0.3.13]: https://github.com/karibew/Playright/compare/v0.3.12...v0.3.13
[0.3.12]: https://github.com/karibew/Playright/compare/v0.3.11...v0.3.12
[0.3.11]: https://github.com/karibew/Playright/compare/v0.3.10...v0.3.11
[0.3.10]: https://github.com/karibew/Playright/compare/v0.3.9...v0.3.10
[0.3.9]: https://github.com/karibew/Playright/compare/v0.3.8...v0.3.9
[0.3.8]: https://github.com/karibew/Playright/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/karibew/Playright/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/karibew/Playright/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/karibew/Playright/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/karibew/Playright/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/karibew/Playright/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/karibew/Playright/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/karibew/Playright/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/karibew/Playright/releases/tag/v0.3.0
