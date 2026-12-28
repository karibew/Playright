# PlayRight — Feature & Source Map

Authoritative system contracts live in [`ARCHITECTURE.md`](ARCHITECTURE.md). This map links features and capabilities to verified source paths, entry points, and tests.

## Source Organization & Indexing Notes

Post-PR `#269` (`v1.6.0`), the workspace is decomposed into focused modules across Rust, TypeScript, and Swift:

- **TypeScript SDK (`packages/test/src/`):** 35 modular `.ts` files (including `audits/*.ts` and extracted `apiRequest.ts`, `browserContext.ts`, `networkTypes.ts`, `pageObjects.ts`, `utils.ts`, `workerFixtures.ts`, `clockSource.ts`, `serializeArg.ts`), plus 104 SDK tests under `packages/test/tests/`.
- **Rust Workspace (`crates/`):** Monoliths split into `crates/playright-cdp/src/engine/`, `crates/playright-daemon/src/rpc/`, `crates/playright-cli/src/{local_http.rs,util.rs,results_common.rs}`, and externalized web UI templates in `crates/playright-cli/assets/*.html`; 69 legacy integration test binaries consolidated into 10 workspace integration binaries sharing `crates/playright-cli/tests/common/mod.rs`.
- **Swift helper (`swift/playright-webkit/main.swift`):** Uses a standalone `swiftc` build via `crates/playright-webkit/build.rs` (not a SwiftPM `Sources/<Module>/` layout), so Swift dependencies must be traced via this Markdown map and direct inspection.
- **Dynamic consumers & cross-language IPC:** Always combine targeted `astack map --scope <dir>` queries with this Markdown feature map when tracing CLI ↔ daemon ↔ SDK ↔ Swift contracts.

## F-001 · Wire Protocol & Locator AST
- Core framing (`'M'` MessagePack / `'J'` JSON), `RpcRequest`/`RpcResponse`, `Command`, `ErrorCode`, and `ContextCapsule`: `crates/playright-protocol/src/lib.rs`, `crates/playright-protocol/src/framing.rs`.
- Action batching (`BatchStep`) and semantic locator AST (`LocatorChain`): `crates/playright-protocol/src/batch.rs`, `crates/playright-protocol/src/locator.rs`.
- TypeScript IPC client mirror: `packages/test/src/ipc.ts`.

## F-002 · Engine Abstraction & Shared DOM/Locator Scripts
- Engine traits (`BrowserEngine`, `EngineContext`, `EnginePage`), process memory tracking, and zero-dep `GlobMatcher` / shared utilities: `crates/playright-engine/src/lib.rs`, `crates/playright-engine/src/process_mem.rs`, `crates/playright-engine/src/shared.rs`.
- Injected DOM, Shadow DOM, actionability, and pre-installed locator scripts: `crates/playright-engine/src/dom_js.rs`, `crates/playright-engine/src/locator_js.rs`.

## F-003 · Chromium CDP Engine
- Minimal pipe-based CDP transport (`--remote-debugging-pipe` FD 3/4), launcher, `"playright"` isolated world, and modular engine implementation: `crates/playright-cdp/src/lib.rs`, `crates/playright-cdp/src/launcher.rs`, `crates/playright-cdp/src/transport.rs`, `crates/playright-cdp/src/isolated_world.rs`, `crates/playright-cdp/src/engine/{mod.rs,context.rs,page.rs,handles.rs,router.rs,router_tests.rs,state.rs,utils.rs}`.
- Tests: `crates/playright-cli/tests/phase1_acceptance.rs`, `crates/playright-cli/tests/browser_chromium.rs` (`browser_chromium/v036_cdp_session.rs`, `phase4_acceptance.rs`, `phase5_acceptance.rs`, `phase6_acceptance.rs`).

## F-004 · Native macOS WebKit & iOS Simulator Safari Engine
- Rust WebKit engine, IPC, zero-copy POSIX SHM frame ring (`SlotRetireGuard`), proxy, and build script: `crates/playright-webkit/src/lib.rs`, `crates/playright-webkit/src/engine.rs`, `crates/playright-webkit/src/transport.rs`, `crates/playright-webkit/src/shm.rs`, `crates/playright-webkit/src/proxy.rs`, `crates/playright-webkit/build.rs`.
- WebKit JS shims: `crates/playright-webkit/src/emulation_shim.js`, `crates/playright-webkit/src/media_emulation_shim.js`, `crates/playright-webkit/src/wheel_shim.js`.
- Swift 6 `WKWebView` helper: `swift/playright-webkit/main.swift`, `swift/playright-webkit/bridging.h`.
- iOS Simulator Safari (`--engine ios-safari`, `playright ios`): `crates/playright-webkit/src/ios_driver.rs`, `crates/playright-webkit/src/ios_simulator.rs`, `crates/playright-cli/src/ios_cmd.rs`.
- Tests: `crates/playright-cli/tests/phase3_acceptance.rs`, `crates/playright-cli/tests/browser_dual_engine.rs` (`browser_dual_engine/webkit_native_network.rs`), `crates/playright-cli/tests/cli_offline.rs` (`cli_offline/ios_simulator.rs`).

## F-005 · Vision, Set-of-Mark & Perceptual Diff
- Zero-copy RGBA processing, WebP encoding, greedy SoM badge compositor, and fixed-point SIMD YIQ perceptual diff: `crates/playright-vision/src/lib.rs`.
- Interactive Visual Review UI & `[5] Matrix Grid` (`playright review`, `v0.5.1` / `v0.8.0`): `crates/playright-cli/src/visual_review.rs`, `crates/playright-cli/assets/visual_review.html`.
- Tests: `crates/playright-cli/tests/cli_offline.rs` (`cli_offline/visual_review.rs`), `crates/playright-cli/tests/browser_chromium.rs` (`browser_chromium/screenshot_options.rs`).

## F-006 · Daemon Core (`playrightd`), Flight Recorder, Hibernation, Budgets & Retention
- Daemon entry, modular RPC dispatch, secret redaction, config, and session/LRU hibernation: `crates/playright-daemon/src/lib.rs`, `crates/playright-daemon/src/rpc/{mod.rs,action_cmds.rs,helpers.rs,locator_cmds.rs,media_cmds.rs,network_cmds.rs,session_cmds.rs}`, `crates/playright-daemon/src/redact.rs`, `crates/playright-daemon/src/config.rs`, `crates/playright-daemon/src/session.rs`.
- In-daemon Black-Box Flight Recorder (`v1.5.0`), smart settle, action recorder, auth vault, disk-spooled video capture: `crates/playright-daemon/src/flight_recorder.rs`, `crates/playright-daemon/src/settle.rs`, `crates/playright-daemon/src/recorder.rs`, `crates/playright-daemon/src/auth.rs`, `crates/playright-daemon/src/video.rs`.
- Process reaper (#92), disk retention (#93), worker budget (#94), live `top` (#95), managed `webServer` leases (#96): `crates/playright-daemon/src/reaper.rs`, `crates/playright-daemon/src/retention.rs`, `crates/playright-daemon/src/budget.rs`, `crates/playright-daemon/src/top.rs`, `crates/playright-daemon/src/web_server.rs`, `crates/playright-daemon/src/web_server/recovery.rs`, `crates/playright-cli/src/top.rs`, `crates/playright-cli/src/top/process.rs`.
- Authenticated remote TCP daemon (`--listen`/`--remote`/`daemon connect ssh://`): `crates/playright-daemon/src/remote.rs`.
- Tests: `crates/playright-daemon/tests/flight_recorder_e2e.rs`, `crates/playright-cli/tests/hardening_acceptance.rs`, `crates/playright-cli/tests/lifecycle_suite.rs` (`orphan_processes`, `worker_budget`, `managed_web_servers`, `remote_daemon`, `hibernation_refs_81`), `crates/playright-cli/tests/cli_offline.rs` (`disk_retention`).

## F-007 · CLI Entry Point, MCP Server & Interactive Modes
- CLI command dispatch, UDS/TCP client, shared loopback HTTP / CLI utilities, session ID resolution, output formatting: `crates/playright-cli/src/main.rs`, `crates/playright-cli/src/client.rs`, `crates/playright-cli/src/local_http.rs`, `crates/playright-cli/src/util.rs`, `crates/playright-cli/src/results_common.rs`, `crates/playright-cli/src/session_id.rs`, `crates/playright-cli/src/format.rs`, `crates/playright-cli/src/init_cmd.rs`, `crates/playright-cli/src/setup_cmd.rs`.
- Multi-session / multi-tab stdio MCP server (`playright mcp`, 26 tools — MCP v2 + native E2E test/heal capsules `v1.5.0`): `crates/playright-cli/src/mcp_server.rs`.
- Interactive debugging, Mission Control v2 watch (`v1.2.0`), live SSE UI mode (`v1.5.0`), Time-Travel trace viewer & redacted "Copy Prompt for AI" (`v0.9.0`), headful recorder, and externalized web UI templates: `crates/playright-cli/src/watch.rs`, `crates/playright-cli/src/ui_mode.rs`, `crates/playright-cli/src/trace_viewer.rs`, `crates/playright-cli/src/headful.rs`, `crates/playright-cli/src/recorder_init.js`, `crates/playright-cli/assets/{html_reporter.html,trace_viewer.html,ui_mode.html,visual_review.html,watch.html}`.
- Tests: `crates/playright-cli/tests/lifecycle_suite.rs` (`mcp_server`, `ui_debug_pause`, `tracing`, `watch_mission_control`).

## F-008 · Test Runner, Reporters & `@crewkit/playright` SDK
- Rust test coordinator (including `--matrix` expansion and persistent worker pools), HTML/blob/merge reporters: `crates/playright-cli/src/test_runner.rs`, `crates/playright-cli/src/html_reporter.rs`, `crates/playright-cli/assets/html_reporter.html`, `crates/playright-cli/src/blob_report.rs`.
- TypeScript SDK entry, runner, worker, fixtures, page/context/request/network modules, locator, expect, frame, handles, HAR/WS, tracing, clock, CDP session:
  `packages/test/src/index.ts`, `packages/test/src/runner.ts`, `packages/test/src/worker.ts`, `packages/test/src/workerFixtures.ts`, `packages/test/src/page.ts`, `packages/test/src/pageObjects.ts`, `packages/test/src/browserContext.ts`, `packages/test/src/apiRequest.ts`, `packages/test/src/networkTypes.ts`, `packages/test/src/utils.ts`, `packages/test/src/serializeArg.ts`, `packages/test/src/locator.ts`, `packages/test/src/expect.ts`, `packages/test/src/frame.ts`, `packages/test/src/handles.ts`, `packages/test/src/har.ts`, `packages/test/src/ws_route.ts`, `packages/test/src/tracing.ts`, `packages/test/src/clock.ts`, `packages/test/src/clockSource.ts`, `packages/test/src/cdpSession.ts`, `packages/test/src/types.ts`, `packages/test/src/ariaTemplate.ts`, `packages/test/src/selectors.ts`, `packages/test/src/cookieJar.ts`, `packages/test/src/download.ts`, `packages/test/src/apiCall.ts`, `packages/test/src/warmup.ts`.
- SDK build & CLI shim: `packages/test/scripts/build.mjs`, `packages/test/scripts/pack-npm.mjs`, `packages/test/bin/playright.mjs`.
- Tests: 10 consolidated workspace integration test binaries (`crates/playright-cli/tests/{browser_chromium,browser_dual_engine,cli_offline,hardening_acceptance,lifecycle_suite,phase1_acceptance,phase2_acceptance,phase3_acceptance,runner_suite}.rs` + `crates/playright-daemon/tests/flight_recorder_e2e.rs`) sharing `crates/playright-cli/tests/common/mod.rs` (`SharedDaemon`), plus 104 SDK tests under `packages/test/tests/` (`aria-snapshot-files.test.ts`, `audits.test.ts`, `expect-extend-merge.test.ts`, `expect-generic-matchers.test.ts`, `mock-vault.test.ts`, `parity-helpers.test.ts`, `perf-optimizations.test.ts`, `runner-registration.test.ts`, `sdk_audit_regressions.test.mjs`, `worker-fixtures.test.ts`).

## F-009 · Built-in Quality Gates, Regression Diff & CI Summary (v0.6.0, v1.1.0, v1.4.0)
- Accessibility (16 WCAG 2.1 rules), Performance budgets (CWV CLS/LCP/FCP/TTFB), Passive Security audit (8 checks), Secret redaction:
  `packages/test/src/audits/index.ts`, `packages/test/src/audits/a11y.ts`, `packages/test/src/audits/perf.ts`, `packages/test/src/audits/security.ts`, `packages/test/src/audits/redact.ts`.
- CLI `--audit` integration: `crates/playright-cli/src/test_runner.rs`, `packages/test/src/worker.ts`.
- Unified regression diff engine (`playright compare <base> <head>`, `v1.1.0`), offline CI/PR summary (`playright ci-summary`, `v1.4.0`), and shared results loader: `crates/playright-cli/src/compare_cmd.rs`, `crates/playright-cli/src/ci_summary_cmd.rs`, `crates/playright-cli/src/results_common.rs`.
- Tests: `packages/test/tests/audits.test.ts`, `trials/realistic-suite/tests/quality-gates.spec.ts`, `crates/playright-cli/tests/cli_offline.rs` (`compare_runs`, `ci_summary`).

## F-010 · Flake Diagnosis, History, Quarantine & Watch Mode (v0.4.0, v0.6.1, v1.5.0)
- 8-category flake diagnosis: `crates/playright-cli/src/flake_diagnosis.rs`.
- Flake history (`.playright/history.jsonl`), scoring, quarantine (`playright flakes`, `--quarantine`): `crates/playright-cli/src/flakes_cmd.rs`.
- Impact-aware watch-on-save (`playright test --watch`): `crates/playright-cli/src/watch_test.rs`.
- Closed-loop self-healing locators (`playright fix --verify`) & migration scanner (`playright migrate --report`): `crates/playright-cli/src/fix_cmd.rs`, `crates/playright-cli/src/migrate_report.rs`.
- Tests: `crates/playright-cli/tests/runner_suite.rs` (`flake_diagnosis`, `watch_and_live_ui`), `crates/playright-cli/tests/cli_offline.rs` (`self_healing_fix`, `migrate_report`).

## F-011 · Autonomous QA (`explore` & `generate`, v0.6.2–v0.9.0)
- Same-origin BFS exploratory bug hunter (`playright explore <url>`, `--audit`, `--engines` dual-engine YIQ drift, `--capture-bugs` redacted WebP captures): `crates/playright-cli/src/explore_cmd.rs`.
- Natural-language test generator (`playright generate "<prompt>"`, deterministic EN/FR default + opt-in `--llm` / `--llm-model` with security guardrails): `crates/playright-cli/src/generate_cmd.rs`.
- Spec: `docs/specs/v0.6.2-autonomous-qa.md`.

## F-012 · Smart Test Selection (`--impacted`) & Mock Vault (`playright mock`, v0.7.0)
- 4-layer git/import/route/config impact engine (`.playright/impact-map.json`): `crates/playright-cli/src/impact.rs`.
- CLI mock vault management & secret leak scanner (`playright mock list|inspect|verify|clean`): `crates/playright-cli/src/mock_cmd.rs`.
- SDK mock vault session (canonicalization, FIFO replay, secret redaction): `packages/test/src/mock-vault.ts`.
- Tests: `packages/test/tests/mock-vault.test.ts` + Rust unit tests in `crates/playright-cli/src/impact.rs` and `crates/playright-cli/src/mock_cmd.rs`.

## F-013 · Benchmarks, Upstream Compatibility, CI, Packaging & Docs Site
- Parallel-agents benchmark harness: `bench/parallel-agents/run.mjs`, `bench/parallel-agents/lib/ps.mjs`, `bench/parallel-agents/lib/reap.mjs`, `bench/parallel-agents/lib/report.mjs`, `bench/parallel-agents/lib/scenario.mjs`, `bench/parallel-agents/lib/tracker.mjs`, `bench/parallel-agents/agents/playwright-browse.mjs`, `bench/parallel-agents/agents/with-server.mjs`, `bench/parallel-agents/test/unit.test.mjs`, `bench/parallel-agents/test/integration.test.mjs`.
- Upstream Playwright compatibility harness (`COMPAT-1`, `#222`–`#229`, PR `#230`, 66/66 passing): `bench/upstream/run.mjs`, `bench/upstream/sync.mjs`, `bench/upstream/cases.mjs`, `bench/upstream/adapter.mjs`, `bench/upstream/report.mjs`, `bench/upstream/report.test.mjs`, `bench/upstream/baseline.json`, `bench/upstream/README.md`.
- Release benchmark script: `scripts/benchmark-release.mjs`.
- CI/Release workflows & packaging: `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `.github/workflows/docs.yml`, `.github/workflows/browser-pins.yml`, `action.yml`, `Formula/playright.rb`, `install.sh`, `Makefile`.
- Docs site & visual assets: `docs/site/`, `docs/assets/`, `skills/playright/SKILL.md`.
