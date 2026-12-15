# PlayRight — Engineering Roadmap & Backlog

> **Live Ownership & Authorization Boundary:** GitHub Issues (`karibew/Playright`) are the authoritative live tracker for team coordination between Antoine (`antoinerg05`) and Loïc (`ricoloic`). Listing a ticket here does **not** authorize starting implementation, creating GitHub issues, pushing, merging, or releasing. Before implementing any ticket, obtain explicit maintainer authorization, then create or claim its GitHub Issue with the matching `area:*` label per [`AGENTS.md`](AGENTS.md).
>
> **Shared Resources & Build Serialization:**
> - **Single Cargo build/test slot:** Never run parallel `cargo clippy` / `cargo test` jobs across lots (per [`AGENTS.md`](AGENTS.md)).
> - **Shared SDK build artifact (`packages/test/dist/`):** Any lot editing `packages/test/src/` must serialize `node packages/test/scripts/build.mjs` and strict `tsc --noEmit` checks before committing `dist/`.

---

## LOT-01 Post-v0.7.0 Documentation & Policy Reconciliation
- [ ] DOC-1 P1 T0 Backfill v0.7.0 release notes in CHANGELOG.md | order 1
- [ ] DOC-2 P1 T0 Reconcile SECURITY.md supported version policy after maintainer confirmation | state owner | order 2
- [ ] DOC-3 P2 T1 Add v0.6.0–v0.7.0 capabilities SVG and README section below line 186 | order 3

- **Status & Classification:** **Approved next direction (awaiting explicit go to execute).** `DOC-1` & `DOC-2` = *Verified discrepancies*; `DOC-3` = *Previously planned enhancement*. (`DOC-4` retired after verifying via `git ls-remote --heads origin` that `refs/heads/main` is the only live remote branch.)
- **Objective & Outcome:** Eliminate factual drift left after the `v0.7.0` release so `CHANGELOG.md`, `SECURITY.md`, and `README.md` accurately reflect the shipped product.
- **Required Changes:**
  - `DOC-1`: Add `## [0.7.0] - 2026-12-15` section to `CHANGELOG.md` summarizing `--impacted` and `playright mock` verified against `crates/playright-cli/src/{impact.rs,mock_cmd.rs}` and `packages/test/src/mock-vault.ts`.
  - `DOC-2`: Confirm intended security support policy with maintainers (e.g., `Latest 0.7.x` vs. rolling `Latest minor release`), then update `SECURITY.md` lines 5–10 accordingly.
  - `DOC-3`: Create `docs/assets/v06-v07-capabilities.svg` and add an illustrated section strictly **below line 186** of `README.md` (lines 1–186 are locked).
- **Relevant Files & Dependencies:** `CHANGELOG.md`, `SECURITY.md`, `README.md` (lines > 186), `docs/assets/v06-v07-capabilities.svg`. No code or SDK dependencies.
- **Acceptance Criteria:**
  - `DOC-1`: `CHANGELOG.md` contains an accurate `0.7.0` section matching shipped code.
  - `DOC-2`: `SECURITY.md` matches the maintainer-confirmed support policy (blocked until policy is confirmed).
  - `DOC-3`: `README.md` lines 1–186 are byte-for-byte identical to `HEAD`, and the new SVG renders cleanly.
- **Verification Strategy:**
  - `diff -u <(git show HEAD:README.md | head -n 186) <(head -n 186 README.md)` exits `0` with empty output.
  - Scoped `git diff` review; independent review before PR ready.
- **Execution Boundaries & Risks:** Docs-only; no application code changes, no remote branch operations, no publication without explicit authorization. `DOC-2` is blocked on maintainer confirmation of the support policy.
- **Parallel Execution:** `DOC-1`, `DOC-2`, and `DOC-3` touch disjoint files and can run in parallel with any feature lot (`LOT-02`–`LOT-04`).

---

## LOT-02 Cross-Viewport & Theme Matrix (`--matrix` + Visual Review Grid) | state proposed
- [ ] MTX-1 P1 T2 Add --matrix CLI flag and matrix expansion in test_runner.rs | order 10
- [ ] MTX-2 P1 T2 Propagate viewport, colorScheme, and engine matrix dimensions in SDK worker | after MTX-1 | order 11
- [ ] MTX-3 P1 T3 Add unified matrix comparison grid and keyboard review flow in playright review | after MTX-1, MTX-2 | order 12
- [ ] MTX-4 P1 T2 Add dual-engine integration and visual review matrix tests | after MTX-2, MTX-3 | order 13

- **Status & Classification:** **Proposed `v0.8.0` flagship (next after `LOT-01`, awaiting explicit go to execute).**
- **Objective & Outcome:** Enable `playright test --matrix` to run `desktop × mobile × dark × light × chromium × webkit` variants in parallel on the warm `playrightd` daemon, and display variant diffs side-by-side in `playright review` for rapid keyboard approval (`a`/`r`/`u`).
- **Required Changes:**
  - `MTX-1`: Define matrix flag/spec syntax and defaults (`desktop`/`mobile`, `light`/`dark`, `chromium`/`webkit`) in `crates/playright-cli/src/main.rs` and `crates/playright-cli/src/test_runner.rs`; encode matrix dimensions in snapshot naming and `.playright-visual.json` without collisions.
  - `MTX-2`: Propagate per-variant viewport, `colorScheme`, and device flags through `packages/test/src/worker.ts` and `packages/test/src/types.ts`, then rebuild and verify `packages/test/dist/`.
  - `MTX-3`: Add grouped matrix grid view to `crates/playright-cli/src/visual_review.rs` (preserving zero-`innerHTML` CSP hardening, CSRF/Host guards, atomic backups, undo, and `--json` mode).
  - `MTX-4`: Add unit and dual-engine integration tests in `crates/playright-cli/tests/visual_review.rs` and SDK tests.
- **Relevant Files & Dependencies:** `crates/playright-cli/src/main.rs`, `crates/playright-cli/src/test_runner.rs`, `crates/playright-cli/src/visual_review.rs`, `packages/test/src/worker.ts`, `packages/test/src/types.ts`, `packages/test/dist/` (shared artifact), `crates/playright-cli/tests/visual_review.rs`.
- **Acceptance Criteria:**
  - `MTX-1`: `--matrix` expands variants deterministically, respects daemon `max_workers` and `max_hot_tabs`, and gracefully skips `webkit` on Linux.
  - `MTX-2`: Workers apply viewport/colorScheme per matrix cell; `packages/test/dist/` passes Bun + Node `stripTypeScriptTypes` fallback and strict `tsc --noEmit`.
  - `MTX-3`: `playright review` groups matrix variants per test, supports `a`/`r`/`u`/`j`/`k` and `--json`, and preserves CSP/CSRF/symlink containment.
  - `MTX-4`: Targeted dual-engine tests and final workspace gate pass cleanly.
- **Verification Strategy:** `nice -n 19 node packages/test/scripts/build.mjs`, `BUN_BIN=/nonexistent node packages/test/scripts/build.mjs && node packages/test/scripts/build.mjs`, strict `tsc --noEmit` on `dist/index.d.ts`, `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (`-j 1` on Silent-Mac), targeted `cargo test ... --test visual_review -- --test-threads=1`, independent adversarial review, and full workspace suite before PR ready.
- **Execution Boundaries & Risks:** Requires creating/claiming a GitHub issue (`area:runner`, `area:sdk`) before implementation. Shared writer conflict on `test_runner.rs`, `worker.ts`, and `packages/test/dist/` if run alongside `LOT-03`.
- **Parallel Execution:** `MTX-3` UI layout can start once `.playright-visual.json` matrix schema is frozen in `MTX-1`. Can run in parallel with `LOT-01`, `LOT-04` (`AQA-2`), and `LOT-05` (serialize Cargo builds).

---

## LOT-03 Live Time-Travel Debugger & "Copy Prompt for AI" | state proposed
- [ ] TTD-1 P1 T2 Extend trace and watch payload with synchronized frame, DOM, console, network, and locator highlight metadata
- [ ] TTD-2 P1 T3 Build frame-by-frame scrubber UI in trace_viewer.rs and watch.rs | after TTD-1
- [ ] TTD-3 P1 T2 Add 1-click redacted "Copy Prompt for AI" bundle generator | after TTD-1, TTD-2
- [ ] TTD-4 P1 T3 Add unit and security-redaction tests for trace scrubber and AI prompt export | after TTD-2, TTD-3

- **Status & Classification:** **Proposed / Unscheduled (`v0.8.x` candidate).**
- **Objective & Outcome:** Upgrade `playright show-trace` / `playright watch` with synchronized frame-by-frame time-travel scrubbing (DOM, console, network, locator highlight) plus a 1-click redacted **"Copy Prompt for AI"** exporter.
- **Required Changes:**
  - `TTD-1`: Enrich trace records in `packages/test/src/tracing.ts` (rebuild `packages/test/dist/`) with locator bounding-box / highlight metadata and synchronized timestamps.
  - `TTD-2`: Implement CSP-safe, zero-`innerHTML` frame scrubber UI in `crates/playright-cli/src/trace_viewer.rs` and `crates/playright-cli/src/watch.rs`.
  - `TTD-3`: Implement "Copy Prompt for AI" serializer reusing secret redaction (`packages/test/src/audits/redact.ts` / Rust redactor) across URLs, headers, cookies, tokens, and form inputs.
  - `TTD-4`: Add unit, integration, and adversarial secret-redaction tests in `crates/playright-cli/tests/tracing.rs`.
- **Relevant Files & Dependencies:** `crates/playright-cli/src/trace_viewer.rs`, `crates/playright-cli/src/watch.rs`, `packages/test/src/tracing.ts`, `packages/test/src/audits/redact.ts`, `packages/test/dist/` (shared artifact), `crates/playright-cli/tests/tracing.rs`.
- **Acceptance Criteria:**
  - Scrubbing updates screenshot, DOM/ARIA state, console, network, and locator highlight in lockstep.
  - "Copy Prompt for AI" outputs a deterministic, secret-redacted Markdown bundle.
  - Local viewer preserves loopback/Host/CSP/token protections per `SECURITY.md`.
- **Verification Strategy:** Independent security/adversarial review (T3 sensitive data), SDK build + `tsc --noEmit`, `cargo clippy ... -D warnings`, targeted `cargo test ... --test tracing -- --test-threads=1`, full suite before PR ready.
- **Execution Boundaries & Risks:** **Security-sensitive (T3):** trace data may contain auth headers, cookies, or PII; redaction must be adversarially verified. Shares `packages/test/dist/` and Cargo build slot with `LOT-02`.
- **Parallel Execution:** Disjoint from `LOT-01`, `LOT-04`, and `LOT-05`. Serialize SDK `dist/` rebuilds and Cargo builds with `LOT-02`.

---

## LOT-04 Autonomous QA Upgrades (`explore` & `generate --llm`) | state proposed
- [ ] AQA-1 P2 T2 Add --audit and --engines dual-engine YIQ drift plus WebP bug captures to playright explore
- [ ] AQA-2 P2 T3 Add optional --llm provider backend (Anthropic, OpenAI, Ollama) with ARIA loop and --verify to playright generate
- [ ] AQA-3 P2 T3 Add security, redaction, and regression tests for explore and generate upgrades | after AQA-1, AQA-2

- **Status & Classification:** **Proposed / Unscheduled (`v0.7.x` / `v0.8.x` candidate).**
- **Objective & Outcome:** Extend `playright explore` with dual-engine YIQ visual drift + quality-gate audits + WebP captures, and add an opt-in `--llm` backend to `playright generate` alongside the deterministic EN/FR parser.
- **Required Changes:**
  - `AQA-1`: Wire `--audit a11y,perf,security` and `--engines chromium,webkit` (YIQ drift via `playright-vision`) + safe WebP bug captures in `crates/playright-cli/src/explore_cmd.rs`.
  - `AQA-2`: Add opt-in `--llm` flag reading `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `PLAYRIGHT_LLM_BASE_URL` (Ollama) with ARIA snapshot → action → export-test → `--verify` loop in `crates/playright-cli/src/generate_cmd.rs`.
  - `AQA-3`: Add mocked-HTTP LLM tests, dual-engine crawl tests, and security/SSRF/key-redaction tests.
- **Relevant Files & Dependencies:** `crates/playright-cli/src/explore_cmd.rs`, `crates/playright-cli/src/generate_cmd.rs`, `crates/playright-vision/src/lib.rs`, `docs/specs/v0.6.2-autonomous-qa.md`.
- **Acceptance Criteria:**
  - `explore --audit all --engines chromium,webkit` flags cross-engine YIQ drift and embeds redacted WebP captures in XSS-safe `index.html`.
  - `generate --llm` passes against mocked provider endpoints, enforces URL/timeout/body-size bounds, never leaks API keys, and keeps deterministic mode as default.
- **Verification Strategy:** Mocked provider unit/integration tests, adversarial security review (SSRF, prompt injection, API key redaction), `cargo clippy ... -D warnings`, targeted `cargo test ... -- --test-threads=1`.
- **Execution Boundaries & Risks:** **Security-sensitive (T3):** external HTTP calls and API keys require strict redaction, URL validation, and bounded timeouts/payloads. No live external LLM API calls in CI tests.
- **Parallel Execution:** `AQA-1` (`explore_cmd.rs`) and `AQA-2` (`generate_cmd.rs`) are disjoint files and can be developed in parallel (serialize Cargo builds).

---

## LOT-05 Architecture & Docs Site Sync (`v0.4.0`–`v0.7.0`) | state proposed
- [ ] ARC-1 P2 T1 Add v0.4.0–v0.7.0 architecture addendum to ARCHITECTURE.md
- [ ] ARC-2 P2 T2 Sync docs/site/ guides and CLI reference with v0.6.0–v0.7.0 commands

- **Status & Classification:** **Optional recommendation (unscheduled).**
- **Objective & Outcome:** Bring `ARCHITECTURE.md` and `docs/site/` up to parity with `v0.4.0`–`v0.7.0` subsystems (`mcp`, `remote`, `ios-safari`, `review`, `audits`, `flakes`, `explore`, `generate`, `--impacted`, `mock`).
- **Required Changes:** Add concise contract summaries to `ARCHITECTURE.md` and update `docs/site/` CLI/SDK guides.
- **Relevant Files & Dependencies:** `ARCHITECTURE.md`, `docs/site/`, `PROJECT-MAP.md`.
- **Acceptance Criteria:** Every shipped `v0.7.0` CLI command and SDK feature is documented in `docs/site/` and summarized in `ARCHITECTURE.md`.
- **Verification Strategy:** Local `docs/site/` build + link check + scoped `git diff` review.
- **Execution Boundaries & Risks:** Docs-only; low risk.
- **Parallel Execution:** Fully parallelizable with any code lot (`LOT-02`–`LOT-04`).

---

## LOT-06 Deferred Major Platforms & Testing Modes (GitHub Backlog) | state deferred
- [ ] PLT-1 P3 T4 Implement Component Testing (experimental-ct) — GitHub #75
- [ ] PLT-2 P3 T4 Add Windows build, runtime transport, and CI pipeline — GitHub #85
- [ ] PLT-3 P3 T4 Add Firefox engine via WebDriver BiDi — GitHub #86

- **Status & Classification:** **Deferred backlog — Open GitHub Issues `#75`, `#85`, `#86` (all labelled `backlog`, assigned to `antoinerg05`).**
- **Objective & Outcome:** Long-term platform and ecosystem expansions deferred until user demand justifies `T4` architectural investment.
- **Required Changes:** Each ticket requires an approved `T4` architecture spec/ADR before implementation (`experimental-ct` bundler bridge for `#75`; Windows transport/reaper/CI for `#85`; `crates/playright-firefox` BiDi crate implementing `BrowserEngine` for `#86`).
- **Relevant Files & Dependencies:** `crates/playright-engine`, `crates/playright-daemon`, `crates/playright-cli`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `packages/test`.
- **Acceptance Criteria:** Defined per-issue in a dedicated `T4` spec prior to execution.
- **Verification Strategy:** Dedicated OS/engine CI matrix jobs + full acceptance suite parity.
- **Execution Boundaries & Risks:** High architectural scope (`T4`), cross-platform CI runners, and maintenance surface. Explicitly deferred (`P3`).
- **Parallel Execution:** Independent at the crate/CI level, but each requires `T4` design approval first.
