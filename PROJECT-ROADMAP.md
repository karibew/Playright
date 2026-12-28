# PlayRight — Engineering Roadmap & Backlog

> **Live Ownership & Authorization Boundary:** GitHub Issues (`karibew/Playright`) are the authoritative live tracker for team coordination between Antoine (`antoinerg05`) and Loïc (`ricoloic`). Listing a ticket here does **not** authorize starting implementation, creating GitHub issues, pushing, merging, or releasing. Before implementing any ticket, obtain explicit maintainer authorization, then create or claim its GitHub Issue with the matching `area:*` label per [`AGENTS.md`](AGENTS.md).
>
> **Shared Resources & Build Serialization:**
> - **Single Cargo build/test slot:** Never run parallel `cargo clippy` / `cargo test` jobs across lots (per [`AGENTS.md`](AGENTS.md)).
> - **Shared SDK build artifact (`packages/test/dist/`):** Any lot editing `packages/test/src/` must serialize `node packages/test/scripts/build.mjs` and strict `tsc --noEmit` checks before committing `dist/`.

---

## Shipped Releases (`v0.7.0`–`v1.6.0`)

- [x] **LOT-01 (`v0.8.0`, `#149`)** — Post-v0.7.0 Docs & Policy Reconciliation (`CHANGELOG.md`, rolling minor `SECURITY.md`, `README.md` capabilities below L186).
- [x] **LOT-02 (`v0.8.0`, `#150`)** — Cross-Viewport & Theme Matrix (`--matrix`, SDK `MatrixCellInfo`, `playright review` `[5] Matrix Grid`).
- [x] **LOT-03 (`v0.9.0`, `#152`)** — Live Time-Travel Debugger & 1-Click Redacted "Copy Prompt for AI" (`show-trace`, `watch`, `tracing.ts`).
- [x] **LOT-04 (`v0.9.0`, `#154`)** — Autonomous QA Upgrades (`explore --audit/--engines/--capture-bugs`, `generate --llm`).
- [x] **LOT-05 (`v0.9.0`)** — `ARCHITECTURE.md` §7 Addendum & `docs/site/` Sync.
- [x] **`v1.0.0`–`v1.0.1` (`#156`, `#158`)** — General Availability (510/510 dual-engine tests, portable strict `.d.ts`) + Security & Reliability Hardening (`0o600` symlink-safe writes, opaque-origin audits, loopback DNS-rebinding guards, zero-`innerHTML` UIs).
- [x] **`v1.1.0` (`#160`)** — Unified Regression Diff Engine (`playright compare <base> <head>`).
- [x] **`v1.2.0` (`#162`)** — Mission Control v2 (`playright watch` live interactive takeover & inspector tabs).
- [x] **`v1.3.0` (`#164`)** — MCP v2 (23 agent-native tools in `playright mcp` with URL validation & secret redaction).
- [x] **`v1.4.0` (`#166`)** — Turnkey CI & PR Summary Generator (`playright ci-summary`), `action.yml` v2, and Agent Skill v1.4.
- [x] **Post-`v1.4.0` Parity Waves 1–4 (`#168`–`#220`, PRs `#171`, `#186`, `#193`, `#194`, `#208`, `#216`, `#221`)** — ~45 Playwright parity & reliability fixes across SDK, CDP, engine, daemon, and runner validated against 13 unmodified upstream open-source E2E suites.

### `v1.5.0` Shipped Tracks (`#231`–`#260`, PRs `#262`–`#268`)
- [x] **REC-1 (`#231`, `#232`–`#234`, PR `#268`)** — Zero-Overhead In-Daemon Black-Box Flight Recorder: bounded per-`HOT`-tab 6 MiB circular ring buffer with `ADR-006` redaction & hibernation eviction, automatic Attempt-0 `trace.zip` & redacted Failure Capsule materialization.
- [x] **CDP-1 (`#235`, `#236`–`#239`, PR `#264`)** — Parallel Chromium Zero-Flake & Event-Wait Hardening: `Emulation.setFocusEmulationEnabled`, per-`sessionId` `CdpEventDemux`, OOPIF init & dialog/route routing, `Notify` race fix, event-driven waits, and batched `Runtime.releaseObjectGroup`.
- [x] **ENG-1 (`#240`, `#241`–`#243`, PR `#266`)** — Engine Payload & Memory Supercharger: dedicated Chromium `"playright"` isolated world, pre-installed `LOCATOR_RUNTIME_INSTALL_JS` (>99% smaller per-step payloads), and `0600` disk-spooled `VideoRecorder` under `retention-v1`.
- [x] **WCH-1 (`#244`, `#245`–`#247`, PR `#267`)** — Sub-200ms Impact-Aware `--watch` & Live Streaming `--ui`: mtime-indexed `ImportGraphCache`, instant exact-PID cancellation & TTY cbreak controls, and live SSE `GET /api/events` streaming in `playright test --ui`.
- [x] **HEAL-1 (`#248`, `#249`–`#250`, PR `#263`)** — Closed-Loop Self-Healing & Native MCP Test/Heal Capsules: `playright fix --verify` with atomic RAII rollback, verified PR ```` ```suggestion ```` blocks in `ci-summary`, persistent `DaemonConn`, and 3 native MCP tools (`test_run`, `test_get_failure_capsule`, `test_heal_and_verify` — 26 tools total).
- [x] **WK-1 (`#251`, `#254`–`#256`, PR `#265`)** — Swift WebKit Reliability & Wave 1–4 Parity Pack: full US-QWERTY macOS keycode map, non-resizing tiled `fullPage` screenshots, dedicated serial UDS write queue, proxy CORS/multi-page attribution, and `[engines.webkit]` config.
- [x] **VIS-1 (`#252`, `#257`–`#258`, PR `#262`)** — Zero-Copy SHM → Fixed-Point SIMD YIQ Diff & Coalesced Framing in `playright-vision`, `playright-webkit`, and `playright-protocol`.
- [x] **HYG-1 (`#253`, `#259`–`#260`)** — Recursive `compileViaNodeStrip` & nested `dist/` cleanup in `packages/test/scripts/build.mjs`, removal of stale `context.tracing.` warning in `init_cmd.rs`, and repo docs/changelog sync.

### `v1.6.0` Shipped Tracks (`#222`–`#229`, PR `#230`, PR `#269`)
- [x] **COMPAT-1 (`#222`–`#229`, PR `#230`)** — Upstream Playwright test-suite compatibility harness (`bench/upstream/`, 66/66 upstream fixture/hook compatibility) plus runner & SDK parity fixes (`#223` unnamed project fixture options, `#224` config-helper suite hook guard, `#225` premature status-0 worker exit detection, `#226`–`#229` worker/automatic fixture lifecycle, suite hook failure reporting, and `testInfo.skip` handling).
- [x] **Two-Pass Codebase, Runtime, Test Suite & CI Optimization + `--release` Benchmark Refresh (PR `#269`)** — SDK -78.5% worker cold boot & -50% IPC overhead, persistent worker pool, zero-copy SHM (`SlotRetireGuard`), pre-installed JS stubs, zero-dep `GlobMatcher`, monolith splits (`cdp/engine/`, `daemon/rpc/`, `cli/assets/*.html`, `packages/test/src/`), 69 → 10 consolidated integration test binaries + `tests/common/mod.rs`, CI caching + 104 SDK tests, and verified `--release` benchmark refresh (`721 ms` / `64.6 MB` 20-test suite, `188.5 MB` 15-session RSS, `79 ms` warm open, `422.2 MB` dual-engine RSS).

---

## Upcoming Planning

All planned post-`v1.4.0` tracks (`#222`–`#260`) have shipped in `v1.5.0` and `v1.6.0`. New proposals belong in GitHub Discussions (`Product brainstorm`, `#98`) and active engineering items are tracked live in GitHub Issues (`karibew/Playright`).

---

## Closed Former Deferred Backlog (`#75`, `#85`, `#86`)

- [x] **Closed (`#75`)** — Component Testing (`experimental-ct`) — closed on GitHub.
- [x] **Closed (`#85`)** — Windows build, runtime transport, and CI pipeline — closed on GitHub.
- [x] **Closed (`#86`)** — Firefox engine via WebDriver BiDi — closed on GitHub.
