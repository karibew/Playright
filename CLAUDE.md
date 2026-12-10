# PlayRight — working rules for agents

Rust workspace (`crates/`), TypeScript SDK `@crewkit/playright` (`packages/test`), Swift WebKit helper
(`swift/playright-webkit`). Current contracts: `ARCHITECTURE.md`. `docs/specs/` holds dated plans, not current state.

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
- An independent reviewer reads each change before it goes to a PR on `main`.
- The agent pushes, opens the PR, merges it (merge commit) once CI is green and the review favourable, tags and runs the release. Never a force push.
- Release: bump `version` in `Cargo.toml` (workspace) and `packages/test/package.json` to the same value; tag the merge commit on `origin/main` (annotated, `vX.Y.Z`) and push the tag: `.github/workflows/release.yml` refuses a mismatch, builds, publishes the GitHub release and npm. Then commit the release's `playright.rb` asset (checksums match its `SHA256SUMS`) to `Formula/playright.rb` on `main` with `[skip ci]`, and put upgrade notes above the generated release notes.

## README numbers
- The benchmark figures in `README.md` are a promise to users: change one only with the user's agreement, and only from a release-build measurement (`cargo test --release`).
