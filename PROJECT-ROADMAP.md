# PlayRight — Engineering Roadmap & Backlog

> **Live Ownership & Authorization Boundary:** GitHub Issues (`karibew/Playright`) are the authoritative live tracker for team coordination between Antoine (`antoinerg05`) and Loïc (`ricoloic`). Listing a ticket here does **not** authorize starting implementation, creating GitHub issues, pushing, merging, or releasing. Before implementing any ticket, obtain explicit maintainer authorization, then create or claim its GitHub Issue with the matching `area:*` label per [`AGENTS.md`](AGENTS.md).
>
> **Shared Resources & Build Serialization:**
> - **Single Cargo build/test slot:** Never run parallel `cargo clippy` / `cargo test` jobs across lots (per [`AGENTS.md`](AGENTS.md)).
> - **Shared SDK build artifact (`packages/test/dist/`):** Any lot editing `packages/test/src/` must serialize `node packages/test/scripts/build.mjs` and strict `tsc --noEmit` checks before committing `dist/`.

---

## Shipped Releases (`v0.7.0`–`v1.4.0` & Post-`v1.4.0` Parity Waves 1–4)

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

---

## Active Engineering Tracks (Post-`v1.4.0`, `#222`–`#260`)

### Upstream Playwright Compatibility & Runner/SDK Parity (`ricoloic`)
- [ ] **COMPAT-1 (`#222`–`#229`)** — Upstream Playwright test-suite compatibility harness (`#222`) plus runner & SDK parity fixes (`#223` unnamed project fixture options, `#224` config-helper suite hook guard, `#225` premature status-0 worker exit detection, `#226`–`#229` worker/automatic fixture lifecycle, suite hook failure reporting, and `testInfo.skip` handling).

### Track 1 · Zero-Overhead In-Daemon "Black-Box Flight Recorder" (`antoinerg05`)
- [ ] **REC-1 (`#231`, sub-issues `#232`–`#234`)** — Bounded per-`HOT`-tab circular flight recorder ring buffer with `ADR-006` secret redaction & hibernation eviction (`#232`), automatic Attempt-0 first-failure `trace.zip` & redacted AI Failure Capsule materialization (`#233`), and memory/redaction/eviction test coverage (`#234`).

### Track 2 · Parallel Chromium Zero-Flake & Event-Wait Hardening (`antoinerg05`)
- [ ] **CDP-1 (`#235`, sub-issues `#236`–`#239`)** — Replace per-action `Page.bringToFront` with `Emulation.setFocusEmulationEnabled(true)` (`#236`), per-`sessionId` CDP event demultiplexing (`#237`), OOPIF target init / `cdp_session_id` dialog & route routing / `Notify` race fix (`#238`), and event-driven CDP waits + batched `releaseObjectGroup` (`#239`).

### Track 3 · Engine Payload & Memory Supercharger (`antoinerg05`)
- [ ] **ENG-1 (`#240`, sub-issues `#241`–`#243`)** — Dedicated Chromium `"playright"` isolated world & console `RemoteObject` release (`#241`), pre-installed `LOCATOR_RUNTIME_CORE` per isolated world with re-init fallback (`#242`), and `0600` disk-spooled `VideoRecorder` under `retention-v1` (`#243`).

### Track 4 · Sub-200ms Impact-Aware `--watch` & Live Streaming `--ui` (`antoinerg05`)
- [ ] **WCH-1 (`#244`, sub-issues `#245`–`#247`)** — Event-driven debounced file watching + `impact::select_impacted_specs` (`#245`), instant exact-PID in-flight run cancellation & interactive watch filters (`#246`), and live streaming execution progress in `playright test --ui` (`#247`).

### Track 5 · Closed-Loop Self-Healing & Native MCP Test/Heal Capsules (`antoinerg05`)
- [ ] **HEAL-1 (`#248`, sub-issues `#249`–`#250`)** — `playright fix --verify` live daemon locator verification with atomic rollback & verified PR suggestion blocks in `ci-summary` (`#249`), plus persistent UDS socket and native MCP tools (`test_run`, `test_get_failure_capsule`, `test_heal_and_verify`) with redacted Failure Capsules (`#250`).

### Track 6 · Swift WebKit Reliability & Wave 1–4 Parity Pack (`antoinerg05`)
- [ ] **WK-1 (`#251`, sub-issues `#254`–`#256`)** — Fix `mapMacKey` `'A'` (`0x00`) virtual keycode aliasing (`#254`), non-resizing tiled `fullPage` screenshots & off-`@MainActor` UDS framing + pending RPC cleanup (`#255`), and Wave 1–4 WebKit proxy CORS/multi-page attribution + `[engines.webkit]` config (`#256`).

### Track 7 · Zero-Copy SHM → Fixed-Point SIMD YIQ Diff & Coalesced Framing (`antoinerg05`)
- [ ] **VIS-1 (`#252`, sub-issues `#257`–`#258`)** — Zero-copy SHM/RGBA fixed-point SIMD perceptual YIQ diff in `playright-vision` (`#257`) and coalesced framing writes + oversized read-buffer shrinking in `playright-protocol` (`#258`).

### Track 10 · Repo Docs v1.4.0+ Sync, Changelog Backfill & Node.js `build.mjs` Fix (`antoinerg05`)
- [ ] **HYG-1 (`#253`, sub-issues `#259`–`#260`)** — Recursive `compileViaNodeStrip` & nested `dist/` cleanup in `packages/test/scripts/build.mjs` plus removal of stale `context.tracing.` warning in `crates/playright-cli/src/init_cmd.rs` (`#259`), and `PROJECT-CONTEXT.md`, `PROJECT-ROADMAP.md`, and `CHANGELOG.md` `v1.4.0+` sync (`#260`).

---

## Closed Former Deferred Backlog (`#75`, `#85`, `#86`)

- [x] **Closed (`#75`)** — Component Testing (`experimental-ct`) — closed on GitHub.
- [x] **Closed (`#85`)** — Windows build, runtime transport, and CI pipeline — closed on GitHub.
- [x] **Closed (`#86`)** — Firefox engine via WebDriver BiDi — closed on GitHub.
