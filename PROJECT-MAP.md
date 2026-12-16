# PlayRight — Feature & Source Map

Authoritative system contracts live in [`ARCHITECTURE.md`](ARCHITECTURE.md). This map links features and capabilities to verified source paths, entry points, and tests.

## Automatic Source Indexing Scope & Limitations

Verified with `astack map` (Phase 8B engine, 512 KiB limit for JS/TS/Rust/Swift):

- **TypeScript SDK (`--scope packages/test/src`):** `coverage.status = static_only` — **28 TS files, 72 edges, 0 unresolved, 0 oversize** (`page.ts` is now parsed cleanly).
- **Rust CLI (`--scope crates/playright-cli/src`):** `coverage.status = resolution_gaps` — **27 Rust + 1 JS files, 46 edges, 1 unresolved Rust import, 0 oversize**. Cross-crate Rust imports, macros, and non-`src` layouts still require manual confirmation.
- **Swift helper (`swift/playright-webkit/main.swift`):** Uses a standalone `swiftc` build via `crates/playright-webkit/build.rs` (not a SwiftPM `Sources/<Module>/` layout), so Swift dependencies must be traced via this Markdown map and direct inspection.
- **Dynamic consumers & cross-language IPC:** Always combine targeted `astack map --scope <dir>` queries with this Markdown feature map when tracing CLI ↔ daemon ↔ SDK ↔ Swift contracts.

## F-001 · Wire Protocol & Locator AST
- Core framing (`'M'` MessagePack / `'J'` JSON), `RpcRequest`/`RpcResponse`, `Command`, `ErrorCode`, and `ContextCapsule`: `crates/playright-protocol/src/lib.rs`, `crates/playright-protocol/src/framing.rs`.
- Action batching (`BatchStep`) and semantic locator AST (`LocatorChain`): `crates/playright-protocol/src/batch.rs`, `crates/playright-protocol/src/locator.rs`.
- TypeScript IPC client mirror: `packages/test/src/ipc.ts`.

## F-002 · Engine Abstraction & Shared DOM/Locator Scripts
- Engine traits (`BrowserEngine`, `EngineContext`, `EnginePage`) and shared types: `crates/playright-engine/src/lib.rs`, `crates/playright-engine/src/process_mem.rs`.
- Injected DOM, Shadow DOM, actionability, and locator scripts: `crates/playright-engine/src/dom_js.rs`, `crates/playright-engine/src/locator_js.rs`.

## F-003 · Chromium CDP Engine
- Minimal pipe-based CDP transport (`--remote-debugging-pipe` FD 3/4), launcher, and engine implementation: `crates/playright-cdp/src/lib.rs`, `crates/playright-cdp/src/engine.rs`, `crates/playright-cdp/src/launcher.rs`, `crates/playright-cdp/src/transport.rs`.
- Tests: `crates/playright-cli/tests/phase1_acceptance.rs`, `crates/playright-cli/tests/v036_cdp_session.rs`.

## F-004 · Native macOS WebKit & iOS Simulator Safari Engine
- Rust WebKit engine, IPC, POSIX SHM frame ring, proxy, and build script: `crates/playright-webkit/src/lib.rs`, `crates/playright-webkit/src/engine.rs`, `crates/playright-webkit/src/transport.rs`, `crates/playright-webkit/src/shm.rs`, `crates/playright-webkit/src/proxy.rs`, `crates/playright-webkit/build.rs`.
- WebKit JS shims: `crates/playright-webkit/src/emulation_shim.js`, `crates/playright-webkit/src/media_emulation_shim.js`, `crates/playright-webkit/src/wheel_shim.js`.
- Swift 6 `WKWebView` helper: `swift/playright-webkit/main.swift`, `swift/playright-webkit/bridging.h`.
- iOS Simulator Safari (`--engine ios-safari`, `playright ios`): `crates/playright-webkit/src/ios_driver.rs`, `crates/playright-webkit/src/ios_simulator.rs`, `crates/playright-cli/src/ios_cmd.rs`.
- Tests: `crates/playright-cli/tests/phase3_acceptance.rs`, `crates/playright-cli/tests/webkit_native_network.rs`, `crates/playright-cli/tests/ios_simulator.rs`.

## F-005 · Vision, Set-of-Mark & Perceptual Diff
- RGBA processing, WebP encoding, greedy SoM badge compositor, and YIQ perceptual diff: `crates/playright-vision/src/lib.rs`.
- Interactive Visual Review UI & `[5] Matrix Grid` (`playright review`, `v0.5.1` / `v0.8.0`): `crates/playright-cli/src/visual_review.rs`.
- Tests: `crates/playright-cli/tests/visual_review.rs`, `crates/playright-cli/tests/screenshot_options.rs`.

## F-006 · Daemon Core (`playrightd`), Hibernation, Budgets & Retention
- Daemon entry, RPC dispatch, config, and session/LRU hibernation: `crates/playright-daemon/src/lib.rs`, `crates/playright-daemon/src/rpc.rs`, `crates/playright-daemon/src/config.rs`, `crates/playright-daemon/src/session.rs`.
- Smart settle, action recorder, auth vault, video capture: `crates/playright-daemon/src/settle.rs`, `crates/playright-daemon/src/recorder.rs`, `crates/playright-daemon/src/auth.rs`, `crates/playright-daemon/src/video.rs`.
- Process reaper (#92), disk retention (#93), worker budget (#94), live `top` (#95), managed `webServer` leases (#96): `crates/playright-daemon/src/reaper.rs`, `crates/playright-daemon/src/retention.rs`, `crates/playright-daemon/src/budget.rs`, `crates/playright-daemon/src/top.rs`, `crates/playright-daemon/src/web_server.rs`, `crates/playright-cli/src/top.rs`.
- Authenticated remote TCP daemon (`--listen`/`--remote`/`daemon connect ssh://`): `crates/playright-daemon/src/remote.rs`.
- Tests: `crates/playright-cli/tests/orphan_processes.rs`, `crates/playright-cli/tests/disk_retention.rs`, `crates/playright-cli/tests/worker_budget.rs`, `crates/playright-cli/tests/managed_web_servers.rs`, `crates/playright-cli/tests/remote_daemon.rs`, `crates/playright-cli/tests/hibernation_refs_81.rs`.

## F-007 · CLI Entry Point, MCP Server & Interactive Modes
- CLI command dispatch, UDS/TCP client, session ID resolution, output formatting: `crates/playright-cli/src/main.rs`, `crates/playright-cli/src/client.rs`, `crates/playright-cli/src/session_id.rs`, `crates/playright-cli/src/format.rs`, `crates/playright-cli/src/init_cmd.rs`, `crates/playright-cli/src/setup_cmd.rs`.
- Multi-session / multi-tab stdio MCP server (`playright mcp`, 23 tools, MCP v2 `v1.3.0`): `crates/playright-cli/src/mcp_server.rs`.
- Interactive debugging, Mission Control v2 watch (`v1.2.0`), UI mode, Time-Travel trace viewer & redacted "Copy Prompt for AI" (`v0.9.0`), headful recorder: `crates/playright-cli/src/watch.rs`, `crates/playright-cli/src/ui_mode.rs`, `crates/playright-cli/src/trace_viewer.rs`, `crates/playright-cli/src/headful.rs`, `crates/playright-cli/src/recorder_init.js`.
- Tests: `crates/playright-cli/tests/mcp_server.rs`, `crates/playright-cli/tests/ui_debug_pause.rs`, `crates/playright-cli/tests/tracing.rs`, `crates/playright-cli/tests/watch_mission_control.rs`.

## F-008 · Test Runner, Reporters & `@crewkit/playright` SDK
- Rust test coordinator (including `--matrix` expansion, `v0.8.0`), HTML/blob/merge reporters: `crates/playright-cli/src/test_runner.rs`, `crates/playright-cli/src/html_reporter.rs`, `crates/playright-cli/src/blob_report.rs`.
- TypeScript SDK entry, runner, worker, page, locator, expect, frame, handles, network/HAR/WS, tracing, clock, CDP session:
  `packages/test/src/index.ts`, `packages/test/src/runner.ts`, `packages/test/src/worker.ts`, `packages/test/src/page.ts`, `packages/test/src/locator.ts`, `packages/test/src/expect.ts`, `packages/test/src/frame.ts`, `packages/test/src/handles.ts`, `packages/test/src/har.ts`, `packages/test/src/ws_route.ts`, `packages/test/src/tracing.ts`, `packages/test/src/clock.ts`, `packages/test/src/cdpSession.ts`, `packages/test/src/types.ts`, `packages/test/src/ariaTemplate.ts`, `packages/test/src/selectors.ts`, `packages/test/src/cookieJar.ts`, `packages/test/src/download.ts`, `packages/test/src/apiCall.ts`, `packages/test/src/warmup.ts`.
- SDK build & CLI shim: `packages/test/scripts/build.mjs`, `packages/test/scripts/pack-npm.mjs`, `packages/test/bin/playright.mjs`, `packages/test/index.ts`.
- Tests: `packages/test/tests/aria-snapshot-files.test.ts`, `packages/test/tests/expect-extend-merge.test.ts`, `packages/test/tests/expect-generic-matchers.test.ts`, `crates/playright-cli/tests/phase2_acceptance.rs`, `crates/playright-cli/tests/blob_merge_reports.rs`, `crates/playright-cli/tests/reporters_list_github.rs`.

## F-009 · Built-in Quality Gates, Regression Diff & CI Summary (v0.6.0, v1.1.0, v1.4.0)
- Accessibility (16 WCAG 2.1 rules), Performance budgets (CWV CLS/LCP/FCP/TTFB), Passive Security audit (8 checks), Secret redaction:
  `packages/test/src/audits/index.ts`, `packages/test/src/audits/a11y.ts`, `packages/test/src/audits/perf.ts`, `packages/test/src/audits/security.ts`, `packages/test/src/audits/redact.ts`.
- CLI `--audit` integration: `crates/playright-cli/src/test_runner.rs`, `packages/test/src/worker.ts`.
- Unified regression diff engine (`playright compare <base> <head>`, `v1.1.0`) & offline CI/PR summary (`playright ci-summary`, `v1.4.0`): `crates/playright-cli/src/compare_cmd.rs`, `crates/playright-cli/src/ci_summary_cmd.rs`.
- Tests: `packages/test/tests/audits.test.ts`, `trials/realistic-suite/tests/quality-gates.spec.ts`, `crates/playright-cli/tests/compare_runs.rs`, `crates/playright-cli/tests/ci_summary.rs`.

## F-010 · Flake Diagnosis, History, Quarantine & Watch Mode (v0.4.0, v0.6.1)
- 8-category flake diagnosis: `crates/playright-cli/src/flake_diagnosis.rs`.
- Flake history (`.playright/history.jsonl`), scoring, quarantine (`playright flakes`, `--quarantine`): `crates/playright-cli/src/flakes_cmd.rs`.
- Instant watch-on-save (`playright test --watch`): `crates/playright-cli/src/watch_test.rs`.
- Self-healing locators (`playright fix`) & migration scanner (`playright migrate --report`): `crates/playright-cli/src/fix_cmd.rs`, `crates/playright-cli/src/migrate_report.rs`.
- Tests: `crates/playright-cli/tests/flake_diagnosis.rs`, `crates/playright-cli/tests/self_healing_fix.rs`, `crates/playright-cli/tests/migrate_report.rs`.

## F-011 · Autonomous QA (`explore` & `generate`, v0.6.2–v0.9.0)
- Same-origin BFS exploratory bug hunter (`playright explore <url>`, `--audit`, `--engines` dual-engine YIQ drift, `--capture-bugs` redacted WebP captures): `crates/playright-cli/src/explore_cmd.rs`.
- Natural-language test generator (`playright generate "<prompt>"`, deterministic EN/FR default + opt-in `--llm` / `--llm-model` with security guardrails): `crates/playright-cli/src/generate_cmd.rs`.
- Spec: `docs/specs/v0.6.2-autonomous-qa.md`.

## F-012 · Smart Test Selection (`--impacted`) & Mock Vault (`playright mock`, v0.7.0)
- 4-layer git/import/route/config impact engine (`.playright/impact-map.json`): `crates/playright-cli/src/impact.rs`.
- CLI mock vault management & secret leak scanner (`playright mock list|inspect|verify|clean`): `crates/playright-cli/src/mock_cmd.rs`.
- SDK mock vault session (canonicalization, FIFO replay, secret redaction): `packages/test/src/mock-vault.ts`.
- Tests: `packages/test/tests/mock-vault.test.ts` + Rust unit tests in `crates/playright-cli/src/impact.rs` and `crates/playright-cli/src/mock_cmd.rs`.

## F-013 · Benchmarks, CI, Packaging & Docs Site
- Parallel-agents benchmark harness: `bench/parallel-agents/run.mjs`, `bench/parallel-agents/lib/ps.mjs`, `bench/parallel-agents/lib/reap.mjs`, `bench/parallel-agents/lib/report.mjs`, `bench/parallel-agents/lib/scenario.mjs`, `bench/parallel-agents/lib/tracker.mjs`, `bench/parallel-agents/agents/playwright-browse.mjs`, `bench/parallel-agents/agents/with-server.mjs`, `bench/parallel-agents/test/unit.test.mjs`, `bench/parallel-agents/test/integration.test.mjs`.
- Release benchmark script: `scripts/benchmark-release.mjs`.
- CI/Release workflows & packaging: `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `.github/workflows/docs.yml`, `.github/workflows/browser-pins.yml`, `action.yml`, `Formula/playright.rb`, `install.sh`, `Makefile`.
- Docs site & visual assets: `docs/site/`, `docs/assets/`, `skills/playright/SKILL.md`.
