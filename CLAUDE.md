# PlayRight — working rules for agents

Rust workspace (`crates/`), TypeScript SDK `@crewkit/playright` (`packages/test`), Swift WebKit helper
(`swift/playright-webkit`). Current contracts: `ARCHITECTURE.md`. `docs/specs/` holds dated plans, not current state.

## Two people, one repo
Antoine and Loïc work on PlayRight at the same time, each with their own agents. GitHub issues say who does what.
- Ideas not yet decided live in GitHub Discussions, category Ideas, not in issues.
  - The brainstorm discussion ("Product brainstorm") holds one comment per idea, and the debate about an idea goes in replies to that comment.
  - Once an idea is settled, create its issue the usual way (below) and put the discussion comment's URL in the body.
  - `gh` has no discussion commands, so use GraphQL.
    List the Ideas discussions, with their comments:
    `gh api graphql -f query='{ repository(owner: "karibew", name: "Playright") { discussions(first: 20, categoryId: "DIC_kwDOWLqvFM4DNPMB") { nodes { id number title url comments(first: 100) { nodes { id url body author { login } } } } } } }'`
  - Add an idea, with the discussion's `id` from that query:
    `gh api graphql -f query='mutation($d: ID!, $b: String!) { addDiscussionComment(input: { discussionId: $d, body: $b }) { comment { url } } }' -f d=<discussion id> -f b='<idea>'`
  - Reply to an idea: same mutation with `replyToId: <comment id>` in the input.
- Every piece of work has an issue. If there is none yet, create it already claimed and labelled: `gh issue create --assignee @me --label area:<x>`.
- The assignee owns the issue. Before starting, check it: `gh issue view <n> --json assignees`.
  - No assignee: assign yourself first, with `gh issue edit <n> --add-assignee @me`.
  - Assigned to you: carry on.
  - Assigned to someone else: leave it and pick another issue.
  - Free issues: `gh issue list --search "no:assignee -label:blocked" --limit 100`.
- Area labels: `area:cdp`, `area:webkit`, `area:runner`, `area:sdk` or `area:core` names the part of the code an issue touches. Give the PR the same labels as its issue.
  Before starting, list the open PRs in that area: `gh pr list --label area:<x>`. If one touches the files you will change, comment on it with what you plan, and ask your user before going on. Two branches in the same engine file conflict.
- `blocked`: the issue waits on something. Say what in a comment.
- Branch `fix/<n>-<topic>`, `feat/<n>-<topic>` or `docs/<topic>`. Once the first commit exists, push the branch and open a **draft** PR with `Fixes #<n>` in its body, so the other side sees the work. The draft is not reviewed yet: the review gates `gh pr ready` and the merge (see below).
  Never close an issue by hand: the merge closes it.
- Dropping an issue: `gh issue edit <n> --remove-assignee @me`, then comment on where the work stands. Close the draft PR, or say in that comment that it stays open for whoever takes the issue.

## Keep the machine usable
- Builds and tests run on a laptop someone is working on: `nice -n 19`, `cargo … -j 2`, `--test-threads=1`.
- One heavy job at a time (a build, a test batch or a benchmark run). Builders working in parallel must not build or test at the same moment.
- Run targeted tests while working: `nice -n 19 cargo test -j 2 -p playright-cli --test <file> <name> -- --test-threads=1`.
  The full suite is the final gate before delivery, run once, on the branch after `origin/main` is merged into it: `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1`
  (what `make test` and CI run, without the niceness).
- Never `pkill` / `killall`. Stop the daemon with `playright daemon stop`, anything else by its exact PID.

## Before a commit
- `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings` (CI runs it with `-D warnings`).
- `packages/test/dist/` is tracked: after a change in `packages/test/src`, run `node packages/test/scripts/build.mjs` and commit `dist/` with it.

## Review, merge, release
- An independent reviewer (an agent that did not write the change) reads each change before its PR leaves draft. Each person reviews and merges their own PRs: Antoine does not review Loïc's PRs, and Loïc does not review Antoine's.
- The agent pushes, opens the PR, merges it (merge commit) once CI is green and the review favourable, tags and runs the release. Never a force push.
- Order before a merge (the other person may have merged in the meantime):
  1. Merge `origin/main` into the branch.
  2. Only if this PR releases: bump the version (rules below), as the branch's last commit `chore(release): bump to X.Y.Z`.
  3. Run the final gate (clippy, full suite) on that result.
  4. Independent review, then `gh pr ready <n>`. Wait for CI to go green, then merge.
- Releases: Antoine or Loïc, one release at a time. Only a PR whose author is releasing changes the version, and its title starts with `vX.Y.Z:`.
  - Pick the version: `git fetch --tags`, then the patch after the latest tag, unless your user asks for a minor.
  - Check that no other open PR is releasing: none of them has a title starting with `v` and a version (`gh pr list`). If one is, wait until its release is done, then take the next number. A release is done when its tag is pushed and its `Formula/playright.rb` commit is on `main`.
- Release: bump `version` in `Cargo.toml` (workspace) and `packages/test/package.json` to the same value; tag the merge commit on `origin/main` (annotated, `vX.Y.Z`) and push the tag: `.github/workflows/release.yml` refuses a mismatch, builds, publishes the GitHub release and npm. Then commit the release's `playright.rb` asset (checksums match its `SHA256SUMS`) to `Formula/playright.rb` on `main` with `[skip ci]`, and put upgrade notes above the generated release notes.

## README numbers
- The benchmark figures in `README.md` are a promise to users: change one only with the user's agreement, and only from a release-build measurement (`cargo test --release`).
