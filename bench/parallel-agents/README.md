# Parallel-agents benchmark (#91)

What does it cost to run several agents at once, and what do they leave behind? This harness runs
N agent commands in parallel and reports:
- peak memory and CPU time, total and per kind of process (browser, server, runner, daemon);
- the processes still alive afterwards (orphans included);
- disk growth.

The same scenario runs once on Playwright and once on PlayRight.

**It is heavy by design.** Run it when the machine is otherwise idle, never next to other builds,
test batches or benchmarks (`CLAUDE.md`). Its numbers do not go into `README.md` without both of us
agreeing.

## Run it

```sh
# 1. The binary under test: a release build of this checkout.
nice -n 19 cargo build --release -j 2 -p playright-cli

# 2. A workload whose server takes its port from $PORT (see "Workloads"). PlayRight runs a migrated
#    copy: its specs import @crewkit/playright. The Playwright side runs the original.
#    Run from the repo root; the copy is made once (a second cp would nest it). --workload paths
#    are relative to the current directory.
PR_WORKLOAD=bench/parallel-agents/out/workloads/realistic-suite-playright
if [ ! -d "$PR_WORKLOAD" ]; then
  mkdir -p bench/parallel-agents/out/workloads
  cp -cR trials/realistic-suite "$PR_WORKLOAD"   # cp -R on Linux
  (cd "$PR_WORKLOAD" && ../../../../../target/release/playright codemod .)
fi

# 3. A dry run prints the plan (agents, commands, ports, the variables the scenario sets) and starts nothing.
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playright.json --workload $PR_WORKLOAD --dry-run

# 4. The real run, then the same scenario on Playwright. One at a time.
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playright.json --workload $PR_WORKLOAD
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playwright.json

# 5. The same with bad exits (kill -9 a test run at 5 s, mid-suite on both sides; Ctrl+C a browsing agent at 45 s).
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playright.bad-exits.json --workload $PR_WORKLOAD
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playwright.bad-exits.json
```

Without the migrated copy, `playright test` loads the real `@playwright/test` from the copy's
`node_modules`, every spec fails to load, and the run comes out as not valid.

The test agents start the runner itself, not `npx`: a `kill -9` on `npx` leaves the runner running
as an orphan that finishes the suite, which is not the bad exit the scenario means.

A bad exit planned after its agent has already finished makes the run not valid: check the timing
when the suite gets faster.

Each run writes the following to `bench/parallel-agents/out/<time>/` (ignored by git), which is
never deleted:
- `report.md` (also printed) and `report.json`;
- one log per agent;
- each agent's copy of the workload.

Each run also gets a short directory `/tmp/prb-XXXXXX` (`{tmp}`), kept as well. It holds `TMPDIR`
for both tools (`{tmp}/tmpdir`, measured on both sides) and PlayRight's runtime dir
(`{tmp}/rt`). The daemon's Unix socket lives in the runtime dir, and a socket path may not be longer
than 104 bytes on macOS (108 on Linux), which a path under `out/` would exceed.

**Is the run valid?** The report starts with a verdict, and the harness exits 1 when the run is not
valid:
- an agent failed, could not start, or exited before the first sample (its processes went uncounted);
- a stop command failed;
- the run timed out or was interrupted.

Bad-exit agents are expected to fail. Never compare the numbers of a run that is not valid. On
Ctrl+C or at `--timeout-ms`, the harness stops the agents it started (their whole process groups),
then still writes the report.

Options:
- `--out <dir>`: where the run writes.
- `--workload <dir>`: replaces the scenario's workload.
- `--playright <path>`: the binary under test (default `target/release/playright`).
- `--interval-ms`, `--grace-ms`, `--timeout-ms`: sampling period, wait before each leftover check, and overall limit.
- `--reap`: after the report, stops the leftovers by exact pid, checking that pid and start time still match.

## What is measured, and how

- **Attribution.** A process counts for the run when:
  - it is an agent the harness started;
  - its parent counts (parent pid and parent start time both match);
  - it started during the run in the process group of a process that counts (a child whose
    parent died between two samples usually stays in its group);
  - or it started during the run and its command begins with an `attributeCommandPrefixes` entry.
  
  The last rule catches `playrightd`. The CLI starts it with `setsid`, and its parent may exit
  before the first sample. Pointing the prefix at `target/release/playright` keeps the PlayRight
  sessions of other agents on the machine (`~/.local/bin/playright`) out of the numbers. Do not run
  anything else from `target/release/playright` during a benchmark: it would be counted, and
  `--reap` would stop it.
  
  An attributed process stays attributed under its pid and start time after it is reparented to
  pid 1. That is how orphans are found.

  Not caught: a process that leaves its group (`setsid`) after its parent died between two samples,
  without a matching command prefix.
- **Memory:** the sum of RSS over attributed processes, sampled every `--interval-ms`. It counts
  shared pages once per process, so it overstates the real footprint. Compare runs with each other,
  not with the footprint figures in `README.md` (`process_mem.rs` reads `phys_footprint` on macOS).
  The per-category column is each category's share at the moment of the total peak.
- **CPU:** the last `ps` CPU time seen for each attributed process. A process that lives less than
  one sampling period is missed. That is uneven:
  - the PlayRight browsing agent starts one short `playright open` per step, so it is undercounted;
  - the Playwright browsing agent is a single long-lived Node process.
  
  Linux `ps` also rounds CPU time down to the second.
- **Left behind:** attributed processes still alive `--grace-ms` after the last agent exits. If the
  scenario has `stop` commands (PlayRight: `playright daemon stop`), the check runs again after them.
  The PlayRight daemon and its Chrome stay up after a run on purpose (30 min idle timeout), so read
  the "after stop" list for PlayRight.
- **Disk:** `du -sk` of every `diskPaths` entry and of each agent's workload copy, before and after.
- **Bad exits:** `badExits` kills an agent mid-run, to see what an agent killed by its session leaves:
  - `SIGKILL` on the agent process, like `kill -9`;
  - `SIGINT` on its whole process group (`"group": true`), like Ctrl+C in a terminal.

**Differences between the two sides, to state with any result:**
- Playwright runs its own bundled Chromium. PlayRight drives the installed Chrome or
  `chrome-headless-shell`, headless without the GPU process.
- PlayRight shares one daemon and one browser across agents. Playwright starts one browser per runner or agent.

## Scenarios

```jsonc
{
  "name": "…",
  "tool": "playwright | playright",
  "extends": "base.json",                        // optional: start from another scenario, replace its top-level keys
  "workload": "../../../trials/realistic-suite", // relative to the scenario file; --workload replaces it
  "portBase": 4300,                               // agent i gets PORT=portBase+i
  "env": { "CI": "1" },                           // for every agent and the stop commands
  "agents": [
    {
      "name": "tests",
      "count": 2,
      "copyWorkload": true,  // own copy (copy-on-write clone) under out/agents/<id>, used as cwd
      "command": ["node", "node_modules/@playwright/test/cli.js", "test", "--workers=2"], // not npx: kill -9 must hit the runner itself
      "env": {},
      "startDelayMs": 0
    }
  ],
  "badExits": [{ "agent": "tests-0", "afterMs": 15000, "signal": "SIGKILL", "group": false }],
  "attributeCommandPrefixes": ["{playright}"],
  "stop": [["{playright}", "daemon", "stop"]],
  "categories": [{ "name": "browser", "pattern": "Chrom|WebKit" }], // regexes on the command, first match wins
  "diskPaths": ["{tmp}/tmpdir", "{tmp}/rt"]
}
```

Placeholders in commands, env values and paths:
- `{bench}`: this directory.
- `{out}`: the run's output directory.
- `{tmp}`: the run's short directory under `/tmp`, for paths with a length limit and for `TMPDIR`.
- `{workload}`: the workload directory.
- `{workdir}`: the agent's copy, or the workload when the agent has no copy.
- `{port}` and `{index}`: the agent's port and its index among all agents.
- `{playright}`: the binary under test.

Every agent also gets `PORT` and `AGENT_INDEX` in its environment.

The PlayRight scenarios set `PLAYRIGHT_RUNTIME_DIR` to `{tmp}/rt`. The benchmark then has its own
daemon, browser and disk, and leaves the daemon your sessions use alone. Both sides set `TMPDIR` to
`{tmp}/tmpdir`, so what each tool leaves in its temp folder is measured.

## Agents

- `agents/with-server.mjs <health url> <server…> -- <agent…>` starts a server in its own process
  group, waits until it answers (60 s at most), runs the agent, then stops the whole group and waits
  until every member is gone. This is an agent that starts its own dev server for its worktree.
  SIGINT or SIGTERM to the wrapper is passed on to the agent and also stops the server, so the
  wrapper itself leaves nothing behind. It shows up as `wrapper` in the report.
- `agents/playwright-browse.mjs`: one Node process and one Chromium, like an agent driving
  Playwright (Playwright MCP). Each step is `goto`, then an aria snapshot and a screenshot, then a pause.
- `agents/playright-browse.sh`: the same steps through `playright open` (navigate, settle and
  capture) in the agent's own session, on the shared daemon.
- Browsing agents take these env variables:
  - `BASE_URL` (default `http://127.0.0.1:$PORT`), `BROWSE_PATHS` and `STEPS`;
  - `THINK_MS`: the model's thinking time between actions. It matters: PlayRight freezes an idle
    session after 30 s and hibernates it after 10 min.

## Workloads

`trials/realistic-suite` (untracked for now, see #89) is the default workload. Its
`playwright.config.ts` pins port 4173; for this benchmark, change it so that each copy gets its
own port and its own server:

```ts
const PORT = Number(process.env.PORT ?? 4173);
```

With `CI=1`, set by the scenarios, `reuseExistingServer` is off, so two copies never share a server
without anyone noticing. Without that change, the test agents fight over port 4173, and the run comes
out as not valid.

That suite's server is a small dependency-free Node server: it costs almost nothing, unlike a
`next dev`. To measure what hurts in practice (one dev server per agent), point `--workload` at a
real Next app, and change the server command in a copy of the scenario.

## Tests

```sh
node --test bench/parallel-agents/test/unit.test.mjs bench/parallel-agents/test/integration.test.mjs
```

CI runs these tests on Linux and macOS. They use fake agents only: `sh`, `sleep`, `curl` and a tiny
Node server, with no browser.

- **Unit:**
  - `ps` parsing, both date orders;
  - attribution: children, orphans, group members, reused pids, a detached daemon, agents never seen;
  - `reap` refusing a reused pid;
  - scenario `extends` and expansion.
- **Integration:**
  - orphans and a SIGKILLed agent, then `--reap`;
  - stop commands and the "after stop" check;
  - `with-server.mjs`, both on a normal exit and on SIGTERM with a grandchild in the server group;
  - a failing agent makes the run not valid;
  - `--dry-run` never prints the inherited environment;
  - a typo in `badExits` is refused before anything starts.

Temporary test folders stay in the OS temp dir.
