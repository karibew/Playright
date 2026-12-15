# PlayRight — Key Decisions

## ADR-001 · Light Parallel Execution Over Raw Feature Bloat (2026-12-11)
- **Source:** GitHub Discussion #98 (`Product brainstorm`)
- **Decision:** PlayRight's primary product direction is being the **lightweight, bounded-compute** runtime for parallel AI browser agents and Playwright E2E suites. Playwright API parity is the baseline entry ticket, not the end goal.
- **Consequence:** Process reaping (#92), disk retention (#93), shared worker budgets (#94), `playright top` (#95), and daemon-managed `webServer` leases (#96) are core architectural invariants in `ARCHITECTURE.md`.

## ADR-002 · Single Shared Control Plane (`playrightd`) & Dual Framing
- **Source:** `ARCHITECTURE.md` §1–§3
- **Decision:** One `playrightd` daemon per OS user over `0600` Unix Domain Socket (`~/.playright/playrightd.sock`), with 1-byte protocol negotiation (`'M'` MessagePack for Rust CLI/MCP, `'J'` UTF-8 JSON for zero-native-dep TypeScript workers).
- **Consequence:** Tab hibernation, SoM vision, telemetry, recorder, auth vault, and locator AST evaluation live once in Rust and are never duplicated across engines or client runtimes.

## ADR-003 · Dual-Engine Native Strategy (Chromium CDP + macOS `WKWebView`)
- **Source:** `ARCHITECTURE.md` §2, `v0.5.0`
- **Decision:** Communicate directly with Chromium over FD 3/4 CDP pipes (`playright-cdp`) and directly with native macOS `WKWebView` via a Swift 6 helper + POSIX shared memory (`playright-webkit`, `swift/playright-webkit`), extended to iOS Simulator Safari (`--engine ios-safari`).
- **Consequence:** Zero Node/Playwright driver overhead and real macOS/iOS WebKit fidelity without shipping custom WebKit forks.

## ADR-004 · Tracked `packages/test/dist/` & Zero-Dependency Runtime Fallbacks
- **Source:** `AGENTS.md`, `CONTRIBUTING.md`, `.github/workflows/ci.yml`
- **Decision:** `packages/test/dist/` is committed to Git; `packages/test/scripts/build.mjs` supports both Bun and Node.js (`>= 22.18.0` `stripTypeScriptTypes`) fallback, verified in CI with strict `tsc --noEmit --strict` checks.
- **Consequence:** Any change under `packages/test/src/` must rebuild and commit `packages/test/dist/` in the same PR.

## ADR-005 · Two-Maintainer GitHub Coordination & Independent Review
- **Source:** `AGENTS.md`, `CONTRIBUTING.md`, GitHub Discussion #98
- **Decision:** Antoine (`antoinerg05`) and Loïc (`ricoloic`) coordinate via GitHub Issues (live ownership), `area:*` labels, draft PRs, and GitHub Discussions (Ideas) for undecided proposals. Every PR requires an independent agent review before leaving draft; each maintainer reviews and merges their own PRs; only one release PR (`vX.Y.Z:`) runs at a time.

## ADR-006 · Security-First Local Persistence & Secret Redaction
- **Source:** `SECURITY.md`, `docs/specs/v0.6.0`–`v0.7.0`
- **Decision:** All local runtime state (`playrightd.sock`, `remote.token`, auth profiles, `.playright/history.jsonl`, `.playright/impact-map.json`, `.playright/mocks/*.mock.json`, `playright-audit.json`) uses `0600` permissions, atomic writes, `flock` / `O_NOFOLLOW` where applicable, and automatic secret redaction in logs, reports, and mock vaults.

## ADR-007 · README Benchmark Lock & Serialized Local Build Hygiene
- **Source:** `AGENTS.md`, `CONTRIBUTING.md`
- **Decision:** Lines 1–186 of `README.md` (measured benchmark numbers) are locked unless explicitly approved by the maintainers and backed by `cargo test --release`. Local builds/tests must run serialized (`nice -n 19`, `-j 2` max or `-j 1` on constrained laptops, `--test-threads=1`, one heavy job at a time, never `pkill`/`killall`).

## ADR-008 · Shared Multi-Agent Documentation Structure (2026-12-15)
- **Decision:** Consolidate shared repository rules in [`AGENTS.md`](AGENTS.md) (imported via `@AGENTS.md` from [`CLAUDE.md`](CLAUDE.md)) and maintain shared root docs ([`PROJECT-CONTEXT.md`](PROJECT-CONTEXT.md), [`PROJECT-MAP.md`](PROJECT-MAP.md), [`PROJECT-DECISIONS.md`](PROJECT-DECISIONS.md), [`PROJECT-ROADMAP.md`](PROJECT-ROADMAP.md)) alongside [`ARCHITECTURE.md`](ARCHITECTURE.md). Keep per-maintainer session handoffs local and untracked so shared docs remain portable across contributors and agents.
