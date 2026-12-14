# Contributing to PlayRight

Thank you for contributing to PlayRight. This guide covers how work is coordinated, how to build and test the Rust, TypeScript, and Swift components, and what checks gate a pull request.

For current protocol, lifecycle, and isolation contracts, read [`ARCHITECTURE.md`](ARCHITECTURE.md). (`docs/specs/` holds dated design plans, not current state.)

## Coordination & Issue Workflow

- **Ideas go in Discussions first**: proposals that are not yet decided belong in [GitHub Discussions (Ideas)](https://github.com/karibew/Playright/discussions/categories/ideas), not in issues. Once an idea is settled, open an issue and link the discussion comment URL in the body.
- **Every piece of work has an issue**: before writing code, find an unassigned issue (`no:assignee -label:blocked`) or open a new one with the appropriate `area:*` label.
- **Assignee owns the issue**:
  - Do not start work on an issue assigned to someone else.
  - Claim an unassigned issue by assigning yourself before starting (or leave a comment asking to be assigned if you do not have triage permissions).
  - If an issue is blocked, add the `blocked` label and comment with what it is waiting on.
- **Area labels**: use one or more of:
  - `area:cdp` — Chromium engine (`crates/playright-cdp`)
  - `area:webkit` — WebKit engine & Swift helper (`crates/playright-webkit`, `swift/playright-webkit`)
  - `area:runner` — Test runner, reporters, and CLI (`crates/playright-cli`)
  - `area:sdk` — TypeScript SDK `@crewkit/playright` (`packages/test`)
  - `area:core` — Shared engine, daemon, protocol, vision (`crates/playright-engine`, `crates/playright-daemon`, `crates/playright-protocol`, `crates/playright-vision`)
- **Check open PRs in your area**: before editing shared engine files, check open PRs with the same `area:*` label (`gh pr list --label area:<x>`). If an open PR touches the same files, coordinate in a comment first to avoid conflicts.

## Repository Layout

```text
crates/
  playright-protocol/   # MsgPack/JSON framing, commands, session ID validation
  playright-engine/     # BrowserEngine trait, Shadow DOM & locator JS AST
  playright-cdp/        # FD 3/4 CDP pipe transport & Chromium supervisor
  playright-vision/     # Set-of-Mark compositor, WebP encoding, YIQ visual diff
  playright-daemon/     # playrightd: LRU pool, smart settle, recorder, auth vault
  playright-webkit/     # macOS WebKit engine supervisor, IPC, POSIX SHM frames
  playright-cli/        # Single binary (CLI, daemon, MCP, Mission Control, runner)
packages/test/          # @crewkit/playright TypeScript SDK (dist/ is tracked)
swift/playright-webkit/ # Swift 6 macOS WKWebView helper (compiled by build.rs)
skills/playright/       # Agent skill manual (SKILL.md)
```

## Development Setup

### Prerequisites

- **Rust**: stable toolchain (2021 edition) with `clippy` (`rustup component add clippy`).
- **Node.js**: `>= 22.18.0` (used for building the TypeScript SDK and native TS execution fallback).
- **Bun** (optional, recommended): primary runtime for `@crewkit/playright` tests and `tsc` typechecking.
- **macOS only (WebKit)**: Xcode Command Line Tools (`swiftc`) to compile `swift/playright-webkit/main.swift` targeting `macosx12.0`.

### Building

1. **TypeScript SDK (`@crewkit/playright`)**:
   ```bash
   node packages/test/scripts/build.mjs
   # or: make build-sdk
   ```
   `packages/test/dist/` is tracked in git. Whenever you edit files under `packages/test/src/`, rebuild `dist/` and commit it in the same PR.

   CI also verifies the Node-only `stripTypeScriptTypes` fallback and strict `.d.ts` typechecking:
   ```bash
   BUN_BIN=/nonexistent node packages/test/scripts/build.mjs
   node packages/test/scripts/build.mjs
   bunx --package=typescript@5.8.2 tsc --noEmit --strict packages/test/dist/index.d.ts packages/test/test.d.ts
   ```

2. **Rust workspace & Swift WebKit helper**:
   ```bash
   cargo build
   # Release build + SDK:
   make build
   ```
   On macOS, `crates/playright-webkit/build.rs` automatically invokes `swiftc` on `swift/playright-webkit/main.swift` and `bridging.h` and places the `playright-webkit` binary next to `target/<profile>/playright`. No separate Xcode project or SwiftPM command is needed.

3. **Browser runtime for local E2E tests**:
   ```bash
   cargo run -p playright-cli -- install chromium
   ```
   This downloads and SHA-256-verifies the release-pinned `chrome-headless-shell` binary into `~/.playright/browsers`.

4. **Optional local install from source**:
   ```bash
   make install
   ```

## Running Tests & Lints

PlayRight's acceptance suites launch real browser instances. Keep your machine responsive during local development by using `nice -n 19`, `-j 2`, and `--test-threads=1`, and avoid running multiple heavy builds or test suites concurrently.

- **Targeted integration test** (fast iteration):
  ```bash
  nice -n 19 cargo test -j 2 -p playright-cli --test <test_file> <test_name> -- --test-threads=1
  ```
- **Clippy** (required before every commit; CI runs with `-D warnings`):
  ```bash
  nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings
  ```
- **Benchmark harness unit tests** (no browser required; run if touching `bench/`):
  ```bash
  node --test bench/parallel-agents/test/unit.test.mjs bench/parallel-agents/test/integration.test.mjs
  ```
- **Full test suite** (final gate before marking a PR ready for review):
  ```bash
  nice -n 19 cargo test -j 2 --workspace -- --test-threads=1
  ```
- **Stopping a local daemon**: always use `playright daemon stop` (or kill by exact PID). Never use `pkill` or `killall`.

## Pull Request Process

1. **Branch naming**: use `fix/<issue>-<topic>`, `feat/<issue>-<topic>`, or `docs/<topic>`.
2. **Open a draft PR early**: once your first commit is pushed, open a draft PR with `Fixes #<issue>` in the body and apply the same `area:*` labels as the issue. Do not close issues manually — merging the PR closes them.
3. **Keep history clean without force-pushing**: never force-push shared PR branches.
4. **Before marking ready for review**:
   - Merge `origin/main` into your branch.
   - Run `cargo clippy --workspace --all-targets -- -D warnings`.
   - If `packages/test/src/` changed, rebuild and commit `packages/test/dist/` and typecheck `dist/index.d.ts`.
   - Run the full test suite (`cargo test --workspace -- --test-threads=1`).
   - Complete an independent review, then mark the PR ready and wait for CI (Linux + macOS Apple Silicon) to pass.

## README Benchmark Numbers

The measured benchmark figures in [`README.md`](README.md) are a public commitment to users. Do not modify them unless agreed with maintainers and backed by release-build measurements (`cargo test --release`).

## Releases (Maintainers)

Only one release PR runs at a time, with title prefix `vX.Y.Z:`:
1. Bump `version` identically in `Cargo.toml` (`[workspace.package]`) and `packages/test/package.json`.
2. Update `CHANGELOG.md` with the release date and user-facing changes.
3. After merging to `main`, create and push an annotated tag (`vX.Y.Z`) on the merge commit; `.github/workflows/release.yml` validates version parity, builds release artifacts, and publishes the GitHub Release and `@crewkit/playright` on npm.
4. Update `Formula/playright.rb` with the release's verified SHA-256 checksums (`[skip ci]`).
