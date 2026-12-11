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

# 2. A workload whose server takes its port from $PORT (see "Workloads").

# 3. A dry run prints the plan (agents, commands, ports, the variables the scenario sets) and starts nothing.
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playright.json --dry-run

# 4. The real run, then the same scenario on Playwright.
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playright.json
node bench/parallel-agents/run.mjs --scenario bench/parallel-agents/scenarios/realistic-suite.playwright.json
```

Each run writes the following to `bench/parallel-agents/out/<time>/` (ignored by git), which is
never deleted:
- `report.md` (also printed) and `report.json`;
- one log per agent;
- each agent's copy of the workload.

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
  - or it started during the run and its command begins with an `attributeCommandPrefixes` entry.
  
  The last rule catches `playrightd`. The CLI starts it with `setsid`, and its parent may exit
  before the first sample. Pointing the prefix at `target/release/playright` keeps the PlayRight
  sessions of other agents on the machine (`~/.local/bin/playright`) out of the numbers.
  
  An attributed process stays attributed under its pid and start time after it is reparented to
  pid 1. That is how orphans are found.
- **Memory:** the sum of RSS over attributed processes, sampled every `--interval-ms`. It counts
  shared pages once per process, so it overstates the real footprint. Compare runs with each other,
  not with the footprint figures in `README.md` (`process_mem.rs` reads `phys_footprint` on macOS).
- **CPU:** the last `ps` CPU time seen for each attributed process. A process that lives less than
  one sampling period is missed, so short-lived helpers are undercounted on both sides.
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
  "workload": "../../../trials/realistic-suite", // relative to the scenario file; --workload replaces it
  "portBase": 4300,                               // agent i gets PORT=portBase+i
  "env": { "CI": "1" },                           // for every agent and the stop commands
  "agents": [
    {
      "name": "tests",
      "count": 2,
      "copyWorkload": true,  // own copy (copy-on-write clone) under out/agents/<id>, used as cwd
      "command": ["npx", "playwright", "test", "--workers=2"],
      "env": {},
      "startDelayMs": 0
    }
  ],
  "badExits": [{ "agent": "tests-0", "afterMs": 15000, "signal": "SIGKILL", "group": false }],
  "attributeCommandPrefixes": ["{playright}"],
  "stop": [["{playright}", "daemon", "stop"]],
  "categories": [{ "name": "browser", "pattern": "Chrom|WebKit" }], // regexes on the command, first match wins
  "diskPaths": ["{out}/playright-runtime"]
}
```

Placeholders in commands, env values and paths:
- `{bench}`: this directory.
- `{out}`: the run's output directory.
- `{workload}`: the workload directory.
- `{workdir}`: the agent's copy, or the workload when the agent has no copy.
- `{port}` and `{index}`: the agent's port and its index among all agents.
- `{playright}`: the binary under test.

Every agent also gets `PORT` and `AGENT_INDEX` in its environment.

The PlayRight scenarios set `PLAYRIGHT_RUNTIME_DIR` to `{out}/playright-runtime`. The benchmark
then has its own daemon, browser and disk, and leaves the daemon your sessions use alone.

## Agents

- `agents/with-server.mjs <health url> <server…> -- <agent…>` starts a server in its own process
  group, waits until it answers, runs the agent, then stops the whole group. This is an agent that
  starts its own dev server for its worktree.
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
without anyone noticing.

That suite's server is a small dependency-free Node server: it costs almost nothing, unlike a
`next dev`. To measure what hurts in practice (one dev server per agent), point `--workload` at a
real Next app, and change the server command in a copy of the scenario.

## Tests

```sh
node --test bench/parallel-agents/test/
```

Unit tests cover `ps` parsing (both date orders), attribution (children, orphans, reused pids, a
detached daemon) and scenario expansion. The integration tests run the harness on fake agents
(`sh`, `sleep`, a tiny Node server): no browser and no real server.
