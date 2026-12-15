# PlayRight — Shared Repository Agent Instructions

Rust workspace (`crates/`), TypeScript SDK `@crewkit/playright` (`packages/test`), and macOS Swift WebKit helper (`swift/playright-webkit`).

This file defines **shared, repository-wide rules** for all contributors and AI coding agents (Claude Code, Codex, Antigravity). Personal workflow orchestrators (such as `astack`) and local machine preferences layer on top of these rules without weakening them.

> **Authorization Boundary:** Nothing in this file implicitly authorizes committing, pushing, opening/merging PRs, creating/editing GitHub issues, tagging, publishing releases, or deleting branches. Every external or publication action requires explicit maintainer authorization in the active session.

## Authoritative Documentation

- **System contracts (IPC, lifecycle, isolation, retention):** [`ARCHITECTURE.md`](ARCHITECTURE.md)
- **Project orientation & feature map:** [`PROJECT-CONTEXT.md`](PROJECT-CONTEXT.md), [`PROJECT-MAP.md`](PROJECT-MAP.md)
- **Architecture decisions & roadmap:** [`PROJECT-DECISIONS.md`](PROJECT-DECISIONS.md), [`PROJECT-ROADMAP.md`](PROJECT-ROADMAP.md)
- **Historical design plans (not current state):** `docs/specs/`
- **Contributor & security policies:** [`CONTRIBUTING.md`](CONTRIBUTING.md), [`SECURITY.md`](SECURITY.md)

## Two People, One Repo (GitHub Coordination)

Antoine (`antoinerg05`) and Loïc (`ricoloic`) work on PlayRight concurrently with their own agents. GitHub Issues are the live ownership source of truth.

- **Undecided ideas belong in GitHub Discussions (category: Ideas), not issues.**
  - "Product brainstorm" (#98) holds one comment per idea; debate goes in replies.
  - Once settled, create an issue and link the discussion comment URL in the body.
  - `gh` has no discussion subcommands; use GraphQL:
    - List Ideas discussions & comments:
      `gh api graphql -f query='{ repository(owner: "karibew", name: "Playright") { discussions(first: 20, categoryId: "DIC_kwDOWLqvFM4DNPMB") { nodes { id number title url comments(first: 100) { nodes { id url body author { login } } } } } } }'`
    - Add an idea:
      `gh api graphql -f query='mutation($d: ID!, $b: String!) { addDiscussionComment(input: { discussionId: $d, body: $b }) { comment { url } } }' -f d=<discussion id> -f b='<idea>'`
    - Reply to an idea: same mutation with `replyToId: <comment id>`.
- **Every piece of work has an issue.** If none exists (and issue creation is authorized), create it claimed and labelled: `gh issue create --assignee @me --label area:<x>`.
- **Assignee owns the issue.** Before starting, check `gh issue view <n> --json assignees`:
  - Unassigned: claim first (`gh issue edit <n> --add-assignee @me`).
  - Assigned to you: proceed.
  - Assigned to someone else: leave it and pick another issue (`gh issue list --search "no:assignee -label:blocked" --limit 100`).
- **Area labels:** `area:cdp`, `area:webkit`, `area:runner`, `area:sdk`, `area:core`. Apply the same labels to the PR.
  - Before editing shared files, check `gh pr list --label area:<x>`. If an open PR touches the same files, comment with your plan and ask your user before proceeding.
- **`blocked` label:** explain what the issue is waiting on in a comment.
- **Branches & Draft PRs:** use `fix/<n>-<topic>`, `feat/<n>-<topic>`, or `docs/<topic>`. When authorized to push, open a **draft** PR with `Fixes #<n>` in the body. Never close an issue manually — merging closes it.
- **Dropping an issue:** `gh issue edit <n> --remove-assignee @me`, comment with status, and close or note the draft PR state.

## Machine Hygiene & Local Commands

PlayRight acceptance suites launch real browsers on an active developer machine:

- **Default shared throttle:** use `nice -n 19`, `cargo … -j 2` (or `-j 1` on thermally constrained laptops), and `--test-threads=1`.
- **One heavy job at a time:** never run parallel Cargo builds, tests, or benchmarks, and never cold-compile in separate `CARGO_TARGET_DIR`s.
- **Targeted tests during development:**
  `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`
- **Full suite (final gate, run once after merging `origin/main`):**
  `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
- **Never use `pkill` or `killall`.** Stop the daemon with `playright daemon stop` and any other process by its exact PID.

## Before a Commit

- **Clippy (CI enforces `-D warnings`):**
  `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings`
- **TypeScript SDK (`packages/test/dist/` is tracked in Git):** after any change in `packages/test/src/`, run `node packages/test/scripts/build.mjs`, verify strict `.d.ts` typecheck (`bunx --package=typescript@5.8.2 tsc --noEmit --strict packages/test/dist/index.d.ts packages/test/test.d.ts`) when public types change, and commit `dist/` with the change.
- **Safety & hygiene:**
  - Never read `trials/**/.auth/*`.
  - Never commit local untracked notes or scratch files.
  - Never force-push.

## Review, Merge & Release Gates

- **Independent review:** an agent that did not write the change must review it before the PR leaves draft. Each maintainer reviews and merges their own PRs (Antoine does not review Loïc's PRs and vice versa).
- **Default merge order (when merge/release is explicitly authorized):**
  1. Merge `origin/main` into the branch.
  2. If releasing, add the final commit `chore(release): bump to X.Y.Z` (identical version in `Cargo.toml` `[workspace.package]` and `packages/test/package.json`).
  3. Run the final gate (`clippy` + full workspace test suite).
  4. Complete independent review, mark PR ready (`gh pr ready <n>`), wait for CI (`.github/workflows/ci.yml`) to pass, then merge with a merge commit.
- **Releases (one at a time, PR title `vX.Y.Z:`):**
  - Check `git fetch --tags` and `gh pr list` to ensure no other release PR is in flight. A release finishes only when its annotated tag `vX.Y.Z` is pushed and `Formula/playright.rb` is updated on `main`.
  - Tag the merge commit on `origin/main` (`vX.Y.Z`) and push the tag to run `.github/workflows/release.yml` (which verifies version parity, builds binaries, and publishes the GitHub Release + npm).
  - Verify all 4 checksums against `SHA256SUMS`, commit `Formula/playright.rb` on `main` with `[skip ci]`, and add `## Highlights & Upgrade Notes` above the generated GitHub Release notes.

## README Benchmark Lock

- **Lines 1–186 of [`README.md`](README.md) (benchmark figures and core claims) are locked.** Change a benchmark figure only with the maintainer's explicit agreement and backed by a release-build measurement (`cargo test --release`).

## Maintainer-Specific Local Preferences (Optional / Non-Default)

These apply **only when explicitly requested by the active maintainer** and never override shared CI/review gates without explicit instruction:

- **Silent-Mac local throttle (Antoine):** tighten Cargo concurrency to `-j 1`, iterate on code + `nice -n 19 node packages/test/scripts/build.mjs` + independent review before running heavy Rust builds/tests.
- **Maintainer-authorized `[skip ci]` release flow (Antoine):** only when explicitly instructed for a specific PR/release, commits may carry `[skip ci]` and `.github/workflows/release.yml` is then triggered manually via `gh workflow run release.yml --ref vX.Y.Z`. Standard CI remains the repository default.
