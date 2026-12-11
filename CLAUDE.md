# PlayRight — working rules for agents

Rust workspace (`crates/`), TypeScript SDK `@crewkit/playright` (`packages/test`), Swift WebKit helper
(`swift/playright-webkit`). Current contracts: `ARCHITECTURE.md`. `docs/specs/` holds dated plans, not current state.

## Two people, one repo
Antoine and Loïc work on PlayRight at the same time, each with their own agents. GitHub issues say who does what.
- Every piece of work has an issue. If there is none yet, create one before starting.
- The assignee owns the issue. Before starting, check it: `gh issue view <n> --json assignees`.
  No assignee: assign yourself first, with `gh issue edit <n> --add-assignee @me`. Someone else assigned: leave it and pick another issue.
  Pick from the free ones: `gh issue list --search "no:assignee"`.
- Branch `fix/<n>-<topic>` or `feat/<n>-<topic>`. Push it and open a **draft** PR with `Fixes #<n>` in its body as soon as the first commit exists, so the other side sees the work.
  Never close an issue by hand: the merge closes it.
- Labels: `area:cdp`, `area:webkit`, `area:runner`, `area:sdk` or `area:core` marks the part of the code an issue touches. Before starting, look for open PRs labelled with the same area (`gh pr list --label area:<x>`): two branches in the same engine file conflict, so coordinate before you start. `blocked` means the issue waits on something; say what in a comment.
- Dropping an issue: remove yourself as assignee and leave a comment saying where the work stands.

## Keep the machine usable
- Builds and tests run on a laptop someone is working on: `nice -n 19`, `cargo … -j 2`, `--test-threads=1`.
- One heavy job at a time (a build, a test batch or a benchmark run). Builders working in parallel must not build or test at the same moment.
- Run targeted tests while working: `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`.
  The full suite is the final gate before delivery, run once: `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
  (what `make test` and CI run, without the niceness).
- Never `pkill` / `killall`. Stop the daemon with `playright daemon stop`, anything else by its exact PID.

## Before a commit
- `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (CI runs it with `-D warnings`).
- `packages/test/dist/` is tracked: after a change in `packages/test/src`, run `node packages/test/scripts/build.mjs` and commit `dist/` with it.

## Review, merge, release
- An independent reviewer (an agent that did not write the change) reads each change before it goes to a PR on `main`. Each person reviews and merges their own PRs: Antoine does not review Loïc's PRs, and Loïc does not review Antoine's.
- The agent pushes, opens the PR, merges it (merge commit) once CI is green and the review favourable, tags and runs the release. Never a force push.
- Before merging, merge `origin/main` into the branch (the other person may have merged since). Run the final gate on the result, not on the stale branch.
- Releases: Antoine or Loïc, one release at a time. A feature PR does not change the version. The person releasing bumps the version in the last commit of their PR, right before merging it.
  Before bumping, run `git fetch --tags` and take the version after the latest tag. Then check that no other open PR changes the version (`gh pr list`, look for `chore(release)`). If one does, let that release finish first, then take the next number.
- Release: bump `version` in `Cargo.toml` (workspace) and `packages/test/package.json` to the same value; tag the merge commit on `origin/main` (annotated, `vX.Y.Z`) and push the tag: `.github/workflows/release.yml` refuses a mismatch, builds, publishes the GitHub release and npm. Then commit the release's `playright.rb` asset (checksums match its `SHA256SUMS`) to `Formula/playright.rb` on `main` with `[skip ci]`, and put upgrade notes above the generated release notes.

## README numbers
- The benchmark figures in `README.md` are a promise to users: change one only with the user's agreement, and only from a release-build measurement (`cargo test --release`).
