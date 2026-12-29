#!/usr/bin/env node
// Parallel-agents benchmark (#91): runs N agent commands at once, samples the memory and CPU of
// every process they start, then reports what is still alive and what the disk gained.
//
//   node bench/parallel-agents/run.mjs --scenario <file.json> [options]
//
// See README.md next to this file for the scenario format and the caveats of the numbers.
// Exit status: 0 when the run is valid, 1 when it is not (an agent failed, was never seen, or
// the run was interrupted or timed out), 2 on a usage error.
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { snapshot as psSnapshot, procKey } from './lib/ps.mjs';
import { Tracker } from './lib/tracker.mjs';
import { expand, loadScenario, planAgents } from './lib/scenario.mjs';
import { renderMarkdown } from './lib/report.mjs';
import { reap } from './lib/reap.mjs';

// Ctrl+C reaches the harness's whole process group, `ps` included: a `ps` killed that way makes
// execFileSync throw. Retry, so an interrupt never costs the report.
function snapshot() {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return psSnapshot();
    } catch (err) {
      if (attempt >= 3) throw err;
    }
  }
}

/** The agent ended because of `signal`: killed by it, or it caught it and exited with 128 + n. */
function diedOf(exit, signal) {
  return exit.signal === signal || exit.code === 128 + os.constants.signals[signal];
}

const BENCH_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_DIR = path.resolve(BENCH_DIR, '..', '..');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const { values: opts } = parseArgs({
  options: {
    scenario: { type: 'string' },
    workload: { type: 'string' },
    out: { type: 'string' },
    playright: { type: 'string' },
    'interval-ms': { type: 'string', default: '500' },
    'grace-ms': { type: 'string', default: '3000' },
    'timeout-ms': { type: 'string', default: '1800000' },
    reap: { type: 'boolean', default: false },
    'dry-run': { type: 'boolean', default: false },
    help: { type: 'boolean', default: false },
  },
});

if (opts.help || !opts.scenario) {
  console.log(`usage: node bench/parallel-agents/run.mjs --scenario <file.json>
  --workload <dir>     workload directory (overrides the scenario's), relative to the current directory
  --out <dir>          where logs, copies and the report go (default bench/parallel-agents/out/<time>)
  --playright <path>   binary under test (default target/release/playright)
  --interval-ms <n>    sampling period (default 500)
  --grace-ms <n>       wait before each leftover check (default 3000)
  --timeout-ms <n>     stop the agents after this long (default 30 min)
  --reap               after the report, stop leftovers by exact pid (pid + start time checked)
  --dry-run            print the plan and exit`);
  process.exit(opts.help ? 0 : 2);
}

const stamp = new Date().toISOString().replace(/[:.]/g, '-');
const outDir = path.resolve(opts.out ?? path.join(BENCH_DIR, 'out', stamp));
const playright = path.resolve(opts.playright ?? path.join(REPO_DIR, 'target', 'release', 'playright'));
const scenario = loadScenario(path.resolve(opts.scenario), { workload: opts.workload && path.resolve(opts.workload) });
// {tmp}: a short directory for paths with a length limit (the daemon's Unix socket: 104 bytes on
// macOS, 108 on Linux) and for TMPDIR. Created for a real run only; kept, like the output dir.
const tmpDir = opts['dry-run'] ? '/tmp/prb-XXXXXX' : fs.mkdtempSync('/tmp/prb-');
const vars = { bench: BENCH_DIR, out: outDir, workload: scenario.workload, playright, tmp: tmpDir };
const agents = planAgents(scenario, vars);

const agentIds = new Set(agents.map((a) => a.id));
for (const bad of scenario.badExits ?? []) {
  if (!agentIds.has(bad.agent)) {
    console.error(`badExits: no agent named ${bad.agent} (agents: ${[...agentIds].join(', ')})`);
    process.exit(2);
  }
}

if (opts['dry-run']) {
  console.log(JSON.stringify({ outDir, tmpDir, playright, scenario: scenario.name, agents, badExits: scenario.badExits ?? [] }, null, 2));
  process.exit(0);
}

fs.mkdirSync(path.join(outDir, 'logs'), { recursive: true });
fs.mkdirSync(path.join(tmpDir, 'tmpdir'), { recursive: true });
for (const agent of agents) {
  if (!agent.copyFrom) continue;
  fs.mkdirSync(path.dirname(agent.workdir), { recursive: true });
  // Copy-on-write clone on APFS (macOS) and reflink-capable Linux filesystems: cheap and isolated.
  const cpArgs = process.platform === 'darwin' ? ['-cR'] : ['-R', '--reflink=auto'];
  execFileSync('cp', [...cpArgs, agent.copyFrom, agent.workdir]);
}

const diskPaths = (scenario.diskPaths ?? []).map((p) => expand(p, vars));
for (const agent of agents) if (agent.workdir) diskPaths.push(agent.workdir);
const diskBefore = measureDisk(diskPaths);

const baseline = snapshot();
const ownGroup = baseline.find((p) => p.pid === process.pid)?.pgid;
const tracker = new Tracker({
  baselineKeys: new Set(baseline.map(procKey)),
  commandPrefixes: (scenario.attributeCommandPrefixes ?? []).map((p) => expand(p, vars)),
  categories: (scenario.categories ?? []).map(({ name, pattern }) => ({ name, pattern: new RegExp(pattern) })),
  excludePgids: ownGroup == null ? [] : [ownGroup],
});

let interrupted = null;
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => { interrupted = signal; });

const timeline = [];
const startedAt = Date.now();
const sample = () => {
  const s = tracker.observe(snapshot());
  timeline.push({ t: Date.now() - startedAt, rssKb: s.rssKb, live: s.live });
};

const running = new Map();
for (const agent of agents) {
  if (agent.startDelayMs) {
    // Keep sampling while waiting, so agents already started are seen even if they exit fast.
    const until = Date.now() + agent.startDelayMs;
    while (Date.now() < until && !interrupted) {
      sample();
      await sleep(Math.min(Number(opts['interval-ms']), until - Date.now()));
    }
  }
  if (interrupted) break;
  const log = fs.openSync(path.join(outDir, 'logs', `${agent.id}.log`), 'a');
  const child = spawn(agent.command[0], agent.command.slice(1), {
    cwd: agent.cwd,
    env: { ...process.env, ...agent.env },
    stdio: ['ignore', log, log],
    detached: true, // its own process group, as a terminal would give it
  });
  fs.closeSync(log);
  tracker.addRoot(child.pid);
  const record = { id: agent.id, pid: child.pid, startedAfterMs: Date.now() - startedAt, exit: null };
  running.set(agent.id, record);
  child.on('exit', (code, signal) => {
    record.exit = { code, signal, afterMs: Date.now() - startedAt };
  });
  child.on('error', (err) => {
    record.exit = { code: null, signal: null, error: err.message, afterMs: Date.now() - startedAt };
  });
  sample();
}

const timers = [];
for (const bad of scenario.badExits ?? []) {
  const target = running.get(bad.agent);
  if (!target) continue; // not started (interrupted)
  const delay = Math.max(0, (bad.afterMs ?? 0) - (Date.now() - startedAt));
  const timer = setTimeout(() => {
    if (target.exit) {
      // The agent finished before its bad exit: the scenario did not test what it says.
      target.badExit = { missed: true, plannedAtMs: bad.afterMs ?? 0, exitedAtMs: target.exit.afterMs };
      return;
    }
    try {
      process.kill(bad.group ? -target.pid : target.pid, bad.signal ?? 'SIGKILL');
      target.badExit = { signal: bad.signal ?? 'SIGKILL', group: !!bad.group, afterMs: Date.now() - startedAt };
    } catch (err) {
      target.badExit = { error: err.message };
    }
  }, delay);
  timers.push(timer);
}

const interval = Number(opts['interval-ms']);
const deadline = startedAt + Number(opts['timeout-ms']);
let timedOut = false;
while ([...running.values()].some((r) => !r.exit)) {
  if (interrupted) break;
  if (Date.now() > deadline) {
    timedOut = true;
    break;
  }
  sample();
  await sleep(interval);
}
for (const timer of timers) clearTimeout(timer);
// Every agent exited before some bad exits were due: their timers were just cancelled, so mark
// those as missed here (an interrupted or timed-out run is not valid anyway).
if (!interrupted && !timedOut) {
  for (const bad of scenario.badExits ?? []) {
    const target = running.get(bad.agent);
    if (target?.exit && !target.badExit) {
      target.badExit = { missed: true, plannedAtMs: bad.afterMs ?? 0, exitedAtMs: target.exit.afterMs };
    }
  }
}
const wallMs = Date.now() - startedAt;

// Interrupted or timed out: stop the agents the harness started (their whole groups), so the
// harness itself does not leave them behind. What they spawned outside their groups is reported.
const stoppedByHarness = [];
if (interrupted || timedOut) {
  sample();
  for (const record of running.values()) {
    if (record.exit) continue;
    stoppedByHarness.push(record.id);
    for (const signal of ['SIGTERM', 'SIGKILL']) {
      try { process.kill(-record.pid, signal); } catch { break; }
      for (let i = 0; i < 30 && !record.exit; i += 1) await sleep(100);
      if (record.exit) break;
    }
  }
}

const graceMs = Number(opts['grace-ms']);
await sleep(graceMs);
let procs = snapshot();
tracker.observe(procs);
const afterRun = tracker.alive(procs);

const stopResults = [];
for (const command of scenario.stop ?? []) {
  const argv = command.map((part) => expand(part, vars));
  try {
    execFileSync(argv[0], argv.slice(1), { env: { ...process.env, ...expandEnv(scenario.env, vars) }, stdio: 'pipe' });
    stopResults.push({ command: argv, ok: true });
  } catch (err) {
    stopResults.push({ command: argv, ok: false, error: String(err.stderr ?? err.message).trim() });
  }
}
let afterStop = null;
if (stopResults.length) {
  await sleep(graceMs);
  procs = snapshot();
  tracker.observe(procs);
  afterStop = tracker.alive(procs);
}

const badExitIds = new Set((scenario.badExits ?? []).map((b) => b.agent));
const problems = [];
if (interrupted) problems.push(`interrupted by ${interrupted}`);
if (timedOut) problems.push(`timed out after ${opts['timeout-ms']} ms`);
if (stoppedByHarness.length) problems.push(`stopped by the harness: ${stoppedByHarness.join(', ')}`);
const unobservedPids = new Set(tracker.unobservedRoots());
for (const record of running.values()) {
  if (unobservedPids.has(record.pid)) problems.push(`${record.id} exited before the first sample: its processes are not counted`);
  if (record.exit?.error && badExitIds.has(record.id)) {
    problems.push(`${record.id} could not start: ${record.exit.error}`);
  } else if (record.badExit?.missed) {
    problems.push(`${record.id} exited at ${(record.badExit.exitedAtMs / 1000).toFixed(1)} s, before its bad exit at ${(record.badExit.plannedAtMs / 1000).toFixed(1)} s: the bad exit did not happen`);
  } else if (record.badExit?.signal && !record.badExit.group && record.exit && !diedOf(record.exit, record.badExit.signal)) {
    // The agent exited on its own just as the signal went out (it was a zombie not yet reaped).
    problems.push(`${record.id} exited on its own (${record.exit.signal ?? `exit ${record.exit.code}`}) as its bad exit was sent: the bad exit did not happen`);
  } else if (record.badExit?.error) {
    problems.push(`${record.id}: the bad exit could not be sent (${record.badExit.error})`);
  }
  if (badExitIds.has(record.id) || !record.exit) continue;
  if (record.exit.error) problems.push(`${record.id} could not start: ${record.exit.error}`);
  else if (record.exit.code !== 0) problems.push(`${record.id} failed (${record.exit.signal ?? `exit ${record.exit.code}`}), see logs/${record.id}.log`);
}
for (const s of stopResults) if (!s.ok) problems.push(`stop command failed: ${s.command.join(' ')}`);

const diskAfter = measureDisk(diskPaths);
const report = {
  scenario: scenario.name,
  tool: scenario.tool,
  host: { platform: process.platform, arch: process.arch },
  playright: scenario.tool === 'playright' ? playright : undefined,
  valid: problems.length === 0,
  problems,
  outDir,
  tmpDir,
  startedAt,
  wallMs,
  timedOut,
  interrupted,
  samples: tracker.samples,
  intervalMs: interval,
  agents: [...running.values()],
  peak: tracker.peak,
  cpuSecondsByCategory: tracker.cpuByCategory(),
  processesSeen: tracker.tracked.size,
  leftovers: { afterRun: afterRun.map(brief), afterStop: afterStop && afterStop.map(brief) },
  stop: stopResults,
  disk: diskPaths.map((p, i) => ({ path: p, beforeKb: diskBefore[i], afterKb: diskAfter[i] })),
  timeline,
};
fs.writeFileSync(path.join(outDir, 'report.json'), JSON.stringify(report, null, 2));
const markdown = renderMarkdown(report);
fs.writeFileSync(path.join(outDir, 'report.md'), markdown);
console.log(markdown);

if (opts.reap) {
  const left = afterStop ?? afterRun;
  await Promise.all(left.map((entry) => reap(entry)));
}
process.exit(report.valid ? 0 : 1);

function brief(entry) {
  return { pid: entry.pid, lstart: entry.lstart, category: entry.category, command: entry.command.slice(0, 160) };
}

function expandEnv(env, v) {
  return Object.fromEntries(Object.entries(env ?? {}).map(([k, val]) => [k, expand(String(val), v)]));
}

function measureDisk(paths) {
  return paths.map((p) => {
    if (!fs.existsSync(p)) return 0;
    try {
      return Number(execFileSync('du', ['-sk', p], { encoding: 'utf8' }).split(/\s+/)[0]);
    } catch {
      return null;
    }
  });
}
