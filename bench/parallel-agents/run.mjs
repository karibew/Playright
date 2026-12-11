#!/usr/bin/env node
// Parallel-agents benchmark (#91): runs N agent commands at once, samples the memory and CPU of
// every process they start, then reports what is still alive and what the disk gained.
//
//   node bench/parallel-agents/run.mjs --scenario <file.json> [options]
//
// See README.md next to this file for the scenario format and the caveats of the numbers.
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { snapshot, procKey } from './lib/ps.mjs';
import { Tracker } from './lib/tracker.mjs';
import { expand, loadScenario, planAgents } from './lib/scenario.mjs';
import { renderMarkdown } from './lib/report.mjs';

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
  --workload <dir>     workload directory (overrides the scenario's)
  --out <dir>          where logs, copies and the report go (default bench/parallel-agents/out/<time>)
  --playright <path>   binary under test (default target/release/playright)
  --interval-ms <n>    sampling period (default 500)
  --grace-ms <n>       wait before each leftover check (default 3000)
  --timeout-ms <n>     stop sampling after this long (default 30 min)
  --reap               after the report, stop leftovers by exact pid (pid + start time checked)
  --dry-run            print the plan and exit`);
  process.exit(opts.help ? 0 : 2);
}

const stamp = new Date().toISOString().replace(/[:.]/g, '-');
const outDir = path.resolve(opts.out ?? path.join(BENCH_DIR, 'out', stamp));
const playright = path.resolve(opts.playright ?? path.join(REPO_DIR, 'target', 'release', 'playright'));
const scenario = loadScenario(path.resolve(opts.scenario), { workload: opts.workload });
const vars = { bench: BENCH_DIR, out: outDir, workload: scenario.workload, playright };
const agents = planAgents(scenario, vars);

if (opts['dry-run']) {
  console.log(JSON.stringify({ outDir, playright, scenario: scenario.name, agents }, null, 2));
  process.exit(0);
}

fs.mkdirSync(path.join(outDir, 'logs'), { recursive: true });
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
const tracker = new Tracker({
  baselineKeys: new Set(baseline.map(procKey)),
  commandPrefixes: (scenario.attributeCommandPrefixes ?? []).map((p) => expand(p, vars)),
  categories: (scenario.categories ?? []).map(({ name, pattern }) => ({ name, pattern: new RegExp(pattern) })),
});

const startedAt = Date.now();
const running = new Map();
for (const agent of agents) {
  if (agent.startDelayMs) await sleep(agent.startDelayMs);
  const log = fs.openSync(path.join(outDir, 'logs', `${agent.id}.log`), 'a');
  const child = spawn(agent.command[0], agent.command.slice(1), {
    cwd: agent.cwd,
    env: { ...process.env, ...agent.env },
    stdio: ['ignore', log, log],
    detached: true, // its own process group, as a terminal would give it
  });
  fs.closeSync(log);
  tracker.addRoot(child.pid);
  const record = { id: agent.id, pid: child.pid, startedAt: Date.now(), exit: null };
  running.set(agent.id, record);
  child.on('exit', (code, signal) => {
    record.exit = { code, signal, afterMs: Date.now() - startedAt };
  });
  child.on('error', (err) => {
    record.exit = { code: null, signal: null, error: err.message, afterMs: Date.now() - startedAt };
  });
}

for (const bad of scenario.badExits ?? []) {
  const target = running.get(bad.agent);
  if (!target) throw new Error(`badExits: no agent named ${bad.agent}`);
  setTimeout(() => {
    if (target.exit) return;
    try {
      process.kill(bad.group ? -target.pid : target.pid, bad.signal ?? 'SIGKILL');
      target.badExit = { signal: bad.signal ?? 'SIGKILL', group: !!bad.group, afterMs: Date.now() - startedAt };
    } catch (err) {
      target.badExit = { error: err.message };
    }
  }, bad.afterMs ?? 0);
}

const interval = Number(opts['interval-ms']);
const deadline = startedAt + Number(opts['timeout-ms']);
const timeline = [];
let timedOut = false;
while ([...running.values()].some((r) => !r.exit)) {
  if (Date.now() > deadline) {
    timedOut = true;
    break;
  }
  const sample = tracker.observe(snapshot());
  timeline.push({ t: Date.now() - startedAt, rssKb: sample.rssKb, live: sample.live });
  await sleep(interval);
}
const wallMs = Date.now() - startedAt;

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
  afterStop = tracker.alive(procs);
}

const diskAfter = measureDisk(diskPaths);
const report = {
  scenario: scenario.name,
  tool: scenario.tool,
  host: { platform: process.platform, arch: process.arch },
  playright: scenario.tool === 'playright' ? playright : undefined,
  outDir,
  startedAt,
  wallMs,
  timedOut,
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
  for (const entry of left) await reap(entry);
}

function brief(entry) {
  return { pid: entry.pid, category: entry.category, command: entry.command.slice(0, 160) };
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

/** Stops one leftover by its exact pid, only while pid and start time still match. */
async function reap(entry) {
  const stillOurs = () => snapshot().some((p) => p.pid === entry.pid && p.lstart === entry.lstart);
  for (const signal of ['SIGTERM', 'SIGKILL']) {
    if (!stillOurs()) return;
    try {
      process.kill(entry.pid, signal);
    } catch {
      return;
    }
    await sleep(2000);
  }
}
