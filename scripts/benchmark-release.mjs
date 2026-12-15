#!/usr/bin/env node
/**
 * PlayRight reproducible release benchmark harness (#126).
 *
 * Pure Node.js ESM, zero external dependencies.
 *
 * Usage:
 *   node scripts/benchmark-release.mjs [options]
 *
 * Options:
 *   --suite <realistic|snapshot|all>   Suite(s) to run (default: all)
 *   --runs <N>                         Measured iterations per configuration (default: 3)
 *   --workers <N>                      Worker count for realistic suite (default: 4)
 *   --engines <chromium|webkit|both>   Browser engines for realistic suite
 *                                      (default: both on macOS, chromium on Linux)
 *   --daemon-mode <warm|cold>          PlayRight daemon lifecycle (default: warm)
 *   --compare-playwright               Run upstream `npx playwright test` side-by-side
 *   --playright <path>                 PlayRight binary path (default: target/release/playright)
 *   --interval-ms <N>                  Peak RSS sampling interval in ms (default: 200)
 *   --out-json <path>                  Write structured JSON report to this path
 *   --out-md <path>                    Write Markdown report to this path
 *   --dry-run                          Print resolved configuration & metadata without running
 *   --help, -h                         Show help and exit
 */

import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_DIR = path.resolve(SCRIPT_DIR, '..');
const REALISTIC_DIR = path.join(REPO_DIR, 'trials', 'realistic-suite');
const TEST_PKG_DIR = path.join(REPO_DIR, 'packages', 'test');

const DEFAULT_ENGINES = process.platform === 'darwin' ? 'both' : 'chromium';
const PS_ARGS = ['-A', '-ww', '-o', 'pid=', '-o', 'ppid=', '-o', 'pgid=', '-o', 'rss=', '-o', 'command='];
const PS_LINE = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+(.*)$/;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// ---------------------------------------------------------------------------
// CLI parsing
// ---------------------------------------------------------------------------

function printUsage() {
  console.log(`Usage: node scripts/benchmark-release.mjs [options]

Options:
  --suite <realistic|snapshot|all>   Suite(s) to run (default: all)
  --runs <N>                         Measured runs per target (default: 3)
  --workers <N>                      Worker count for realistic suite (default: 4)
  --engines <chromium|webkit|both>   Engines for realistic suite (default: ${DEFAULT_ENGINES})
  --daemon-mode <warm|cold>          PlayRight daemon lifecycle (default: warm)
  --compare-playwright               Run upstream \`npx playwright test\` side-by-side
  --playright <path>                 PlayRight binary (default: target/release/playright)
  --interval-ms <N>                  Peak RSS sampling interval in ms (default: 200)
  --out-json <path>                  Write structured JSON report to path
  --out-md <path>                    Write Markdown comparison report to path
  --dry-run                          Print plan, environment metadata, and warnings; do not run
  --help, -h                         Show this help message

Examples:
  node scripts/benchmark-release.mjs --suite all --runs 3 --workers 4
  node scripts/benchmark-release.mjs --suite realistic --compare-playwright \\
    --out-json docs/benchmarks/v0.3.17.json --out-md docs/benchmarks/v0.3.17.md`);
}

function parsePositiveInt(raw, flagName) {
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 1) {
    throw new Error(`Invalid value for ${flagName}: ${JSON.stringify(raw)} (expected integer >= 1)`);
  }
  return n;
}

function parseCli(argv) {
  let parsed;
  try {
    parsed = parseArgs({
      args: argv,
      strict: true,
      options: {
        suite: { type: 'string', default: 'all' },
        runs: { type: 'string', default: '3' },
        workers: { type: 'string', default: '4' },
        engines: { type: 'string', default: DEFAULT_ENGINES },
        'daemon-mode': { type: 'string', default: 'warm' },
        'compare-playwright': { type: 'boolean', default: false },
        playright: { type: 'string' },
        'interval-ms': { type: 'string', default: '200' },
        'out-json': { type: 'string' },
        'out-md': { type: 'string' },
        'dry-run': { type: 'boolean', default: false },
        help: { type: 'boolean', short: 'h', default: false },
      },
    });
  } catch (err) {
    console.error(`Error: ${err.message}`);
    printUsage();
    process.exit(2);
  }

  const v = parsed.values;
  if (v.help) {
    printUsage();
    process.exit(0);
  }

  const validSuites = new Set(['realistic', 'snapshot', 'all']);
  if (!validSuites.has(v.suite)) {
    throw new Error(`Invalid --suite ${JSON.stringify(v.suite)} (expected realistic, snapshot, or all)`);
  }

  const validEngines = new Set(['chromium', 'webkit', 'both']);
  if (!validEngines.has(v.engines)) {
    throw new Error(`Invalid --engines ${JSON.stringify(v.engines)} (expected chromium, webkit, or both)`);
  }

  const validDaemonModes = new Set(['warm', 'cold']);
  if (!validDaemonModes.has(v['daemon-mode'])) {
    throw new Error(`Invalid --daemon-mode ${JSON.stringify(v['daemon-mode'])} (expected warm or cold)`);
  }

  return {
    suite: v.suite,
    runs: parsePositiveInt(v.runs, '--runs'),
    workers: parsePositiveInt(v.workers, '--workers'),
    engines: v.engines,
    daemonMode: v['daemon-mode'],
    comparePlaywright: v['compare-playwright'],
    playrightBin: path.resolve(v.playright ?? path.join(REPO_DIR, 'target', 'release', 'playright')),
    intervalMs: parsePositiveInt(v['interval-ms'], '--interval-ms'),
    outJson: v['out-json'] ? path.resolve(v['out-json']) : null,
    outMd: v['out-md'] ? path.resolve(v['out-md']) : null,
    dryRun: v['dry-run'],
  };
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/**
 * Compute summary statistics (median, min, max, p95) for a numeric array.
 * Uses linear interpolation (NIST / R-7 / NumPy default) for percentiles.
 */
export function computeStats(rawSamples) {
  const samples = rawSamples.filter((x) => typeof x === 'number' && Number.isFinite(x));
  if (samples.length === 0) {
    return { count: 0, samples: [], median: null, min: null, max: null, p95: null };
  }
  const sorted = [...samples].sort((a, b) => a - b);
  const percentile = (p) => {
    if (sorted.length === 1) return sorted[0];
    const idx = (p / 100) * (sorted.length - 1);
    const lo = Math.floor(idx);
    const hi = Math.ceil(idx);
    if (lo === hi) return sorted[lo];
    return sorted[lo] + (sorted[hi] - sorted[lo]) * (idx - lo);
  };
  const round2 = (n) => Math.round(n * 100) / 100;
  return {
    count: samples.length,
    samples: samples.map(round2),
    median: round2(percentile(50)),
    min: round2(sorted[0]),
    max: round2(sorted[sorted.length - 1]),
    p95: round2(percentile(95)),
  };
}

// ---------------------------------------------------------------------------
// Environment & metadata collection
// ---------------------------------------------------------------------------

function safeExec(cmd, args, opts = {}) {
  try {
    return execFileSync(cmd, args, {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 5000,
      ...opts,
    }).trim();
  } catch {
    return null;
  }
}

function readCargoVersion() {
  try {
    const text = fs.readFileSync(path.join(REPO_DIR, 'Cargo.toml'), 'utf8');
    const section = text.match(/\[workspace\.package\][\s\S]*?(?=\n\[|$)/);
    const scope = section ? section[0] : text;
    const match = scope.match(/^\s*version\s*=\s*"([^"]+)"/m);
    return match ? match[1] : 'unknown';
  } catch {
    return 'unknown';
  }
}

function detectOsPretty() {
  if (process.platform === 'darwin') {
    const prod = safeExec('sw_vers', ['-productName']) ?? 'macOS';
    const ver = safeExec('sw_vers', ['-productVersion']) ?? os.release();
    const build = safeExec('sw_vers', ['-buildVersion']);
    return build ? `${prod} ${ver} (${build})` : `${prod} ${ver}`;
  }
  if (process.platform === 'linux') {
    try {
      const osRelease = fs.readFileSync('/etc/os-release', 'utf8');
      const m = osRelease.match(/^PRETTY_NAME="?([^"\n]+)"?/m);
      if (m) return `${m[1]} (kernel ${os.release()})`;
    } catch {
      // fall through
    }
  }
  return `${os.platform()} ${os.release()}`;
}

function detectCpuModel() {
  if (process.platform === 'darwin') {
    const brand = safeExec('sysctl', ['-n', 'machdep.cpu.brand_string']);
    if (brand) return brand;
  }
  const cpus = os.cpus();
  return cpus[0]?.model?.trim() || 'unknown';
}

function detectProcessNiceness() {
  const raw = safeExec('ps', ['-o', 'nice=', '-p', String(process.pid)]);
  if (raw == null) return 0;
  const n = Number.parseInt(raw, 10);
  return Number.isFinite(n) ? n : 0;
}

function detectBuildProfile(playrightBin) {
  if (!fs.existsSync(playrightBin)) return 'missing';
  const norm = playrightBin.split(path.sep).join('/');
  if (norm.includes('/target/debug/')) return 'debug';
  if (norm.includes('/target/release/')) return 'release';
  return 'release-or-installed';
}

function detectPlaywrightVersion() {
  const pkgPath = path.join(REALISTIC_DIR, 'node_modules', '@playwright', 'test', 'package.json');
  try {
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
    if (pkg.version) return { installed: true, version: String(pkg.version) };
  } catch {
    // fallback to npx playwright --version
  }
  const out = safeExec('npx', ['--no-install', 'playwright', '--version'], { cwd: REALISTIC_DIR });
  if (out) {
    const m = out.match(/(\d+\.\d+\.\d+[^\s]*)/);
    return { installed: true, version: m ? m[1] : out };
  }
  return { installed: false, version: null };
}

function collectMetadata(opts) {
  const gitSha = safeExec('git', ['rev-parse', '--short', 'HEAD'], { cwd: REPO_DIR }) ?? 'unknown';
  const gitFullSha = safeExec('git', ['rev-parse', 'HEAD'], { cwd: REPO_DIR }) ?? 'unknown';
  const gitStatus = safeExec('git', ['status', '--porcelain'], { cwd: REPO_DIR });
  const gitDirty = Boolean(gitStatus && gitStatus.length > 0);
  const bunVersion = safeExec('bun', ['--version']);
  const niceness = detectProcessNiceness();
  const buildProfile = detectBuildProfile(opts.playrightBin);
  const pwInfo = opts.comparePlaywright ? detectPlaywrightVersion() : { installed: null, version: null };

  const warnings = [];
  if (niceness > 0) {
    warnings.push(
      `Process is running with nice=${niceness} (> 0). Scheduling priority throttling skews latency and wall-clock benchmarks; re-run without \`nice\` for publishable numbers.`
    );
  }
  if (buildProfile === 'debug') {
    warnings.push(
      `PlayRight binary appears to be a DEBUG build (${opts.playrightBin}). Publishable benchmarks must use a release build (\`cargo build --release\`).`
    );
  }
  if (buildProfile === 'missing' && (opts.suite === 'realistic' || opts.suite === 'all')) {
    warnings.push(
      `PlayRight binary not found at ${opts.playrightBin}. Run \`make build\` before executing realistic benchmarks.`
    );
  }
  if (gitDirty) {
    warnings.push('Git working tree has uncommitted changes; results may not match a clean tagged commit.');
  }
  if (opts.comparePlaywright && !pwInfo.installed) {
    warnings.push(
      `--compare-playwright requested, but @playwright/test is not installed in trials/realistic-suite. Install with: cd trials/realistic-suite && npm install && npx playwright install chromium webkit`
    );
  }

  return {
    schemaVersion: 1,
    timestamp: new Date().toISOString(),
    playrightVersion: readCargoVersion(),
    gitSha,
    gitFullSha,
    gitDirty,
    buildProfile,
    playrightBin: opts.playrightBin,
    niceness,
    os: {
      platform: os.platform(),
      release: os.release(),
      pretty: detectOsPretty(),
      arch: os.arch(),
    },
    hardware: {
      cpuModel: detectCpuModel(),
      logicalCores: os.cpus().length,
      ramGiB: Math.round((os.totalmem() / (1024 ** 3)) * 10) / 10,
    },
    runtimes: {
      node: process.version,
      bun: bunVersion ? `v${bunVersion.replace(/^v/, '')}` : null,
      playwright: pwInfo.version,
    },
    config: {
      suite: opts.suite,
      runs: opts.runs,
      workers: opts.workers,
      engines: opts.engines,
      daemonMode: opts.daemonMode,
      comparePlaywright: opts.comparePlaywright,
      intervalMs: opts.intervalMs,
    },
    warnings,
    _playwrightInstalled: pwInfo.installed,
  };
}

function printWarnings(warnings) {
  if (!warnings.length) return;
  console.error('\n' + '!'.repeat(76));
  console.error('BENCHMARK WARNINGS:');
  for (const w of warnings) {
    console.error(`  [WARN] ${w}`);
  }
  console.error('!'.repeat(76) + '\n');
}

// ---------------------------------------------------------------------------
// Process tree RSS sampling (zero dependencies, macOS + Linux)
// ---------------------------------------------------------------------------

function snapshotProcesses() {
  try {
    const out = execFileSync('ps', PS_ARGS, {
      encoding: 'utf8',
      env: { ...process.env, LC_ALL: 'C' },
      maxBuffer: 32 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    const procs = [];
    for (const line of out.split('\n')) {
      const m = PS_LINE.exec(line);
      if (!m) continue;
      procs.push({
        pid: Number(m[1]),
        ppid: Number(m[2]),
        pgid: Number(m[3]),
        rssKb: Number(m[4]),
        command: m[5],
      });
    }
    return procs;
  } catch {
    return [];
  }
}

/**
 * Sum RSS (in KiB) of all processes rooted at `rootPids` (including descendants)
 * plus any process whose command line references `matchSubstrings` (e.g., an isolated runtime dir).
 */
function sampleTreeRssKb(rootPids, matchSubstrings = []) {
  const procs = snapshotProcesses();
  if (procs.length === 0) return 0;

  const byParent = new Map();
  const byPid = new Map();
  for (const p of procs) {
    byPid.set(p.pid, p);
    let children = byParent.get(p.ppid);
    if (!children) {
      children = [];
      byParent.set(p.ppid, children);
    }
    children.push(p.pid);
  }

  const included = new Set();
  const queue = [];

  for (const pid of rootPids) {
    if (pid && byPid.has(pid) && !included.has(pid)) {
      included.add(pid);
      queue.push(pid);
    }
  }

  if (matchSubstrings.length > 0) {
    for (const p of procs) {
      if (included.has(p.pid)) continue;
      if (matchSubstrings.some((s) => s && p.command.includes(s))) {
        included.add(p.pid);
        queue.push(p.pid);
      }
    }
  }

  while (queue.length > 0) {
    const cur = queue.pop();
    const children = byParent.get(cur);
    if (!children) continue;
    for (const childPid of children) {
      if (!included.has(childPid)) {
        included.add(childPid);
        queue.push(childPid);
      }
    }
  }

  let totalKb = 0;
  for (const pid of included) {
    totalKb += byPid.get(pid)?.rssKb ?? 0;
  }
  return totalKb;
}

function readDaemonPid(runtimeDir) {
  if (!runtimeDir) return null;
  const pidFile = path.join(runtimeDir, 'playrightd.pid');
  try {
    const raw = fs.readFileSync(pidFile, 'utf8').trim();
    const pid = Number.parseInt(raw, 10);
    return Number.isInteger(pid) && pid > 1 ? pid : null;
  } catch {
    return null;
  }
}

// ---------------------------------------------------------------------------
// Subprocess execution with peak RSS tracking and exact-PID cleanup
// ---------------------------------------------------------------------------

const activeChildren = new Set();
let activeRuntimeDir = null;
let activePlayrightBin = null;

function terminatePidExact(pid) {
  if (!pid || pid <= 1) return;
  try {
    process.kill(pid, 'SIGTERM');
  } catch {
    return;
  }
  setTimeout(() => {
    try {
      process.kill(pid, 0);
      process.kill(pid, 'SIGKILL');
    } catch {
      // already exited
    }
  }, 1500).unref();
}

function runCommandMeasured({
  cmd,
  args,
  cwd,
  env,
  intervalMs = 200,
  extraRootPidFn = null,
  matchSubstrings = [],
}) {
  return new Promise((resolve) => {
    const startedNs = process.hrtime.bigint();
    const child = spawn(cmd, args, {
      cwd,
      env: { ...process.env, ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    if (child.pid) activeChildren.add(child.pid);

    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => {
      stdout += chunk.toString('utf8');
    });
    child.stderr.on('data', (chunk) => {
      stderr += chunk.toString('utf8');
    });

    let peakRssKb = 0;
    let sampleCount = 0;
    const poll = () => {
      const roots = [];
      if (child.pid) roots.push(child.pid);
      if (extraRootPidFn) {
        const extra = extraRootPidFn();
        if (Array.isArray(extra)) {
          for (const p of extra) if (p) roots.push(p);
        } else if (extra) {
          roots.push(extra);
        }
      }
      const rssKb = sampleTreeRssKb(roots, matchSubstrings);
      if (rssKb > peakRssKb) peakRssKb = rssKb;
      sampleCount += 1;
    };

    poll();
    const timer = setInterval(poll, intervalMs);
    timer.unref();

    const finish = (exitCode, signal, error = null) => {
      clearInterval(timer);
      if (child.pid) activeChildren.delete(child.pid);
      const wallMs = Number(process.hrtime.bigint() - startedNs) / 1e6;
      resolve({
        exitCode,
        signal,
        error,
        wallMs: Math.round(wallMs * 100) / 100,
        peakRssMb: Math.round((peakRssKb / 1024) * 100) / 100,
        sampleCount,
        stdout,
        stderr,
      });
    };

    child.on('error', (err) => finish(null, null, err.message));
    child.on('close', (code, signal) => finish(code, signal, null));
  });
}

// ---------------------------------------------------------------------------
// Output parsers (PlayRight JSON, Playwright JSON, fallback text, Snapshot)
// ---------------------------------------------------------------------------

function extractJsonObject(text) {
  const trimmed = text.trim();
  if (!trimmed) return null;
  try {
    return JSON.parse(trimmed);
  } catch {
    // Some commands print prefix/suffix log lines around the JSON block; scan for first `{` to last `}`.
    const start = trimmed.indexOf('{');
    const end = trimmed.lastIndexOf('}');
    if (start !== -1 && end > start) {
      try {
        return JSON.parse(trimmed.slice(start, end + 1));
      } catch {
        return null;
      }
    }
    return null;
  }
}

function parseTestCounts(runner, stdout, stderr) {
  const json = extractJsonObject(stdout);
  if (json && typeof json === 'object' && json.stats && typeof json.stats === 'object') {
    const s = json.stats;
    if (runner === 'playright' && typeof s.passed === 'number') {
      return {
        passed: s.passed ?? 0,
        failed: s.failed ?? 0,
        skipped: s.skipped ?? 0,
        flaky: s.flaky ?? 0,
        interrupted: s.interrupted ?? 0,
        reportedDurationMs: typeof s.durationMs === 'number' ? s.durationMs : null,
        daemonTotalRssMb: typeof s.daemonTotalRssMb === 'number' ? s.daemonTotalRssMb : null,
      };
    }
    if (typeof s.expected === 'number') {
      return {
        passed: s.expected ?? 0,
        failed: s.unexpected ?? 0,
        skipped: s.skipped ?? 0,
        flaky: s.flaky ?? 0,
        interrupted: 0,
        reportedDurationMs: typeof s.duration === 'number' ? Math.round(s.duration * 100) / 100 : null,
        daemonTotalRssMb: null,
      };
    }
  }

  // Text fallback
  const combined = `${stdout}\n${stderr}`;
  const pick = (re) => {
    const m = combined.match(re);
    return m ? Number.parseInt(m[1], 10) : 0;
  };
  return {
    passed: pick(/(\d+)\s+passed\b/),
    failed: pick(/(\d+)\s+failed\b/),
    skipped: pick(/(\d+)\s+skipped\b/),
    flaky: pick(/(\d+)\s+flaky\b/),
    interrupted: pick(/(\d+)\s+interrupted\b/),
    reportedDurationMs: null,
    daemonTotalRssMb: null,
  };
}

function parseSnapshotMedianMs(stdout, stderr) {
  const combined = `${stdout}\n${stderr}`;
  const m = combined.match(/Shared-memory Retina 2560x1600 SoM \+ WebP median\s*=\s*([0-9]+(?:\.[0-9]+)?)\s*ms/i);
  if (m) return Number.parseFloat(m[1]);
  const fallback = combined.match(/median\s*=\s*([0-9]+(?:\.[0-9]+)?)\s*ms/i);
  return fallback ? Number.parseFloat(fallback[1]) : null;
}

// ---------------------------------------------------------------------------
// Daemon helpers (NEVER pkill / killall — always `playright daemon stop`)
// ---------------------------------------------------------------------------

async function stopPlayrightDaemon(playrightBin, runtimeDir) {
  if (!runtimeDir) return;
  try {
    await runCommandMeasured({
      cmd: playrightBin,
      args: ['daemon', 'stop'],
      cwd: REPO_DIR,
      env: { PLAYRIGHT_RUNTIME_DIR: runtimeDir },
      intervalMs: 500,
    });
  } catch {
    // ignore if daemon was not running
  }
}

async function startPlayrightDaemon(playrightBin, runtimeDir) {
  const res = await runCommandMeasured({
    cmd: playrightBin,
    args: ['daemon', 'start'],
    cwd: REPO_DIR,
    env: { PLAYRIGHT_RUNTIME_DIR: runtimeDir },
    intervalMs: 500,
  });
  if (res.exitCode !== 0) {
    throw new Error(`playright daemon start failed (exit ${res.exitCode}): ${res.stderr.trim()}`);
  }
}

// ---------------------------------------------------------------------------
// Suite runners
// ---------------------------------------------------------------------------

function resolveEngineList(enginesFlag) {
  if (enginesFlag === 'both') {
    return process.platform === 'darwin' ? ['chromium', 'webkit'] : ['chromium'];
  }
  if (enginesFlag === 'webkit' && process.platform !== 'darwin') {
    return [];
  }
  return [enginesFlag];
}

async function runRealisticEngine({
  runner,
  engine,
  opts,
  runtimeDir,
}) {
  const iterations = [];
  const baseEnv =
    runner === 'playright'
      ? {
          PLAYRIGHT_RUNTIME_DIR: runtimeDir,
          PLAYRIGHT_TEST_PKG_DIR: TEST_PKG_DIR,
        }
      : {};

  if (runner === 'playright' && opts.daemonMode === 'warm') {
    await stopPlayrightDaemon(opts.playrightBin, runtimeDir);
    await startPlayrightDaemon(opts.playrightBin, runtimeDir);
  }

  for (let i = 1; i <= opts.runs; i += 1) {
    if (runner === 'playright' && opts.daemonMode === 'cold') {
      await stopPlayrightDaemon(opts.playrightBin, runtimeDir);
    }

    const label = `[realistic/${runner}/${engine}] run ${i}/${opts.runs}`;
    console.error(`${label}...`);

    const cmd = runner === 'playright' ? opts.playrightBin : 'npx';
    const args =
      runner === 'playright'
        ? ['test', `--project=${engine}`, `--workers=${opts.workers}`, '--reporter=json']
        : ['--no-install', 'playwright', 'test', `--project=${engine}`, `--workers=${opts.workers}`, '--reporter=json'];

    const res = await runCommandMeasured({
      cmd,
      args,
      cwd: REALISTIC_DIR,
      env: baseEnv,
      intervalMs: opts.intervalMs,
      extraRootPidFn: runner === 'playright' ? () => readDaemonPid(runtimeDir) : null,
      matchSubstrings: runner === 'playright' ? [runtimeDir] : [],
    });

    const counts = parseTestCounts(runner, res.stdout, res.stderr);
    const effectivePeakRssMb =
      counts.daemonTotalRssMb != null
        ? Math.max(res.peakRssMb, counts.daemonTotalRssMb)
        : res.peakRssMb;

    iterations.push({
      run: i,
      ok: res.exitCode === 0,
      exitCode: res.exitCode,
      wallMs: res.wallMs,
      peakRssMb: Math.round(effectivePeakRssMb * 100) / 100,
      sampledPeakRssMb: res.peakRssMb,
      daemonReportedRssMb: counts.daemonTotalRssMb,
      passed: counts.passed,
      failed: counts.failed,
      skipped: counts.skipped,
      flaky: counts.flaky,
      interrupted: counts.interrupted,
    });

    console.error(
      `  -> ${res.exitCode === 0 ? 'PASS' : `FAIL (exit ${res.exitCode})`} ` +
        `wall=${(res.wallMs / 1000).toFixed(2)}s peakRSS=${effectivePeakRssMb.toFixed(1)}MB ` +
        `(${counts.passed} passed, ${counts.failed} failed, ${counts.skipped} skipped)`
    );

    if (runner === 'playright' && opts.daemonMode === 'cold') {
      await stopPlayrightDaemon(opts.playrightBin, runtimeDir);
    }

    if (i < opts.runs) {
      await sleep(300);
    }
  }

  if (runner === 'playright') {
    await stopPlayrightDaemon(opts.playrightBin, runtimeDir);
  }

  const allPassed = iterations.every((it) => it.ok);
  const last = iterations[iterations.length - 1] ?? {};

  return {
    runner,
    engine,
    workers: opts.workers,
    daemonMode: runner === 'playright' ? opts.daemonMode : 'n/a',
    allPassed,
    counts: {
      passed: last.passed ?? 0,
      failed: last.failed ?? 0,
      skipped: last.skipped ?? 0,
      flaky: last.flaky ?? 0,
    },
    wallMs: computeStats(iterations.map((it) => it.wallMs)),
    peakRssMb: computeStats(iterations.map((it) => it.peakRssMb)),
    iterations,
  };
}

async function runRealisticSuite(opts, metadata) {
  const engines = resolveEngineList(opts.engines);
  if (engines.length === 0) {
    return {
      skipped: true,
      reason: `Requested engine '${opts.engines}' is not supported on ${process.platform}.`,
      engines: {},
    };
  }

  if (!fs.existsSync(opts.playrightBin)) {
    return {
      skipped: true,
      reason: `PlayRight binary not found at ${opts.playrightBin}. Build first with \`make build\`.`,
      engines: {},
    };
  }

  // Short /tmp runtime dir to stay well under the 104-byte macOS Unix socket path limit.
  const runtimeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'prb-'));
  activeRuntimeDir = runtimeDir;
  activePlayrightBin = opts.playrightBin;
  const results = { skipped: false, engines: {} };

  try {
    for (const engine of engines) {
      const pr = await runRealisticEngine({
        runner: 'playright',
        engine,
        opts,
        runtimeDir,
      });

      let pw = null;
      if (opts.comparePlaywright) {
        if (metadata._playwrightInstalled) {
          pw = await runRealisticEngine({
            runner: 'playwright',
            engine,
            opts,
            runtimeDir: null,
          });
        } else {
          pw = {
            skipped: true,
            reason: '@playwright/test not installed in trials/realistic-suite',
          };
        }
      }

      let comparison = null;
      if (pw && !pw.skipped && pr.wallMs.median && pw.wallMs.median) {
        const speedup = pw.wallMs.median / pr.wallMs.median;
        const rssRatio =
          pr.peakRssMb.median && pw.peakRssMb.median
            ? pw.peakRssMb.median / pr.peakRssMb.median
            : null;
        comparison = {
          speedupX: Math.round(speedup * 100) / 100,
          wallDeltaMs: Math.round((pw.wallMs.median - pr.wallMs.median) * 100) / 100,
          rssReductionX: rssRatio ? Math.round(rssRatio * 100) / 100 : null,
          rssDeltaMb:
            pr.peakRssMb.median != null && pw.peakRssMb.median != null
              ? Math.round((pw.peakRssMb.median - pr.peakRssMb.median) * 100) / 100
              : null,
        };
      }

      results.engines[engine] = {
        playright: pr,
        playwright: pw,
        comparison,
      };
    }
  } finally {
    await stopPlayrightDaemon(opts.playrightBin, runtimeDir);
    try {
      fs.rmSync(runtimeDir, { recursive: true, force: true });
    } catch {
      // best effort cleanup
    }
    if (activeRuntimeDir === runtimeDir) {
      activeRuntimeDir = null;
      activePlayrightBin = null;
    }
  }

  return results;
}

async function runSnapshotSuite(opts) {
  if (process.platform !== 'darwin') {
    return {
      skipped: true,
      reason: 'Retina 2560x1600 WKWebView snapshot benchmark is macOS-only.',
      budgetMs: 35,
      iterations: [],
    };
  }

  const iterations = [];
  for (let i = 1; i <= opts.runs; i += 1) {
    console.error(`[snapshot/retina-35ms] run ${i}/${opts.runs}...`);
    const res = await runCommandMeasured({
      cmd: 'cargo',
      args: [
        'test',
        '--release',
        '-p',
        'playright-cli',
        '--test',
        'phase3_acceptance',
        'test_retina_snapshot_strict_35ms_budget',
        '--',
        '--ignored',
        '--nocapture',
      ],
      cwd: REPO_DIR,
      env: {},
      intervalMs: opts.intervalMs,
    });

    const reportedMedianMs = parseSnapshotMedianMs(res.stdout, res.stderr);
    iterations.push({
      run: i,
      ok: res.exitCode === 0,
      exitCode: res.exitCode,
      snapshotMedianMs: reportedMedianMs,
      wallMs: res.wallMs,
      peakRssMb: res.peakRssMb,
    });

    console.error(
      `  -> ${res.exitCode === 0 ? 'PASS' : `FAIL (exit ${res.exitCode})`} ` +
        `snapshotMedian=${reportedMedianMs != null ? `${reportedMedianMs}ms` : 'n/a'} ` +
        `wall=${(res.wallMs / 1000).toFixed(2)}s`
    );

    if (i < opts.runs) {
      await sleep(300);
    }
  }

  return {
    skipped: false,
    budgetMs: 35,
    allPassed: iterations.every((it) => it.ok),
    snapshotMs: computeStats(iterations.map((it) => it.snapshotMedianMs)),
    wallMs: computeStats(iterations.map((it) => it.wallMs)),
    iterations,
  };
}

// ---------------------------------------------------------------------------
// Markdown report renderer
// ---------------------------------------------------------------------------

function fmtSec(ms) {
  if (ms == null) return '—';
  return `${(ms / 1000).toFixed(2)}s`;
}

function fmtMs(ms) {
  if (ms == null) return '—';
  return `${ms.toFixed(1)} ms`;
}

function fmtMb(mb) {
  if (mb == null) return '—';
  return `${mb.toFixed(1)} MB`;
}

function fmtCounts(c) {
  if (!c) return '—';
  const parts = [`${c.passed} passed`];
  if (c.failed) parts.push(`${c.failed} failed`);
  if (c.skipped) parts.push(`${c.skipped} skipped`);
  if (c.flaky) parts.push(`${c.flaky} flaky`);
  return parts.join(', ');
}

export function renderMarkdownReport(report) {
  const m = report.metadata;
  const lines = [];

  lines.push(`# PlayRight Benchmark Report — v${m.playrightVersion}`);
  lines.push('');
  lines.push(
    `Generated on ${m.timestamp} from commit \`${m.gitSha}\`${m.gitDirty ? ' (dirty working tree)' : ''}.`
  );
  lines.push('');

  if (m.warnings.length > 0) {
    lines.push('> [!WARNING]');
    for (const w of m.warnings) {
      lines.push(`> - ${w}`);
    }
    lines.push('');
  }

  lines.push('## Environment');
  lines.push('');
  lines.push('| Field | Value |');
  lines.push('| --- | --- |');
  lines.push(`| PlayRight version | \`v${m.playrightVersion}\` (\`${m.gitSha}\`${m.gitDirty ? ', dirty' : ''}) |`);
  lines.push(`| Build profile | \`${m.buildProfile}\` |`);
  lines.push(`| OS / Arch | ${m.os.pretty} (\`${m.os.arch}\`) |`);
  lines.push(`| CPU | ${m.hardware.cpuModel} (${m.hardware.logicalCores} logical cores) |`);
  lines.push(`| RAM | ${m.hardware.ramGiB} GiB |`);
  lines.push(`| Process niceness | \`nice=${m.niceness}\` |`);
  lines.push(`| Node.js | \`${m.runtimes.node}\` |`);
  lines.push(`| Bun | ${m.runtimes.bun ? `\`${m.runtimes.bun}\`` : 'not installed'} |`);
  if (m.config.comparePlaywright) {
    lines.push(
      `| Playwright | ${m.runtimes.playwright ? `\`${m.runtimes.playwright}\`` : 'not installed'} |`
    );
  }
  lines.push(
    `| Benchmark config | suite=\`${m.config.suite}\`, runs=\`${m.config.runs}\`, workers=\`${m.config.workers}\`, engines=\`${m.config.engines}\`, daemon=\`${m.config.daemonMode}\` |`
  );
  lines.push('');

  // Realistic suite section
  if (report.suites.realistic) {
    const r = report.suites.realistic;
    lines.push('## Realistic Suite (`trials/realistic-suite`)');
    lines.push('');
    if (r.skipped) {
      lines.push(`_Skipped: ${r.reason}_`);
      lines.push('');
    } else {
      lines.push(
        '| Engine | Runner | Status | Median Wall | Min / Max | p95 Wall | Median Peak RSS | p95 Peak RSS | Tests |'
      );
      lines.push('| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | --- |');

      for (const [engine, entry] of Object.entries(r.engines)) {
        const pr = entry.playright;
        lines.push(
          `| ${engine} | PlayRight (${pr.daemonMode}) | ${pr.allPassed ? 'PASS' : 'FAIL'} | ` +
            `**${fmtSec(pr.wallMs.median)}** | ${fmtSec(pr.wallMs.min)} / ${fmtSec(pr.wallMs.max)} | ` +
            `${fmtSec(pr.wallMs.p95)} | ${fmtMb(pr.peakRssMb.median)} | ${fmtMb(pr.peakRssMb.p95)} | ${fmtCounts(pr.counts)} |`
        );

        const pw = entry.playwright;
        if (pw && !pw.skipped) {
          lines.push(
            `| ${engine} | Playwright | ${pw.allPassed ? 'PASS' : 'FAIL'} | ` +
              `**${fmtSec(pw.wallMs.median)}** | ${fmtSec(pw.wallMs.min)} / ${fmtSec(pw.wallMs.max)} | ` +
              `${fmtSec(pw.wallMs.p95)} | ${fmtMb(pw.peakRssMb.median)} | ${fmtMb(pw.peakRssMb.p95)} | ${fmtCounts(pw.counts)} |`
          );
        } else if (pw && pw.skipped) {
          lines.push(`| ${engine} | Playwright | SKIPPED | — | — | — | — | — | ${pw.reason} |`);
        }
      }
      lines.push('');

      // Comparison table if Playwright was compared
      const comparisons = Object.entries(r.engines).filter(([, e]) => e.comparison != null);
      if (comparisons.length > 0) {
        lines.push('### Side-by-Side Comparison (PlayRight vs Playwright)');
        lines.push('');
        lines.push('| Engine | PlayRight Median | Playwright Median | Speedup | PlayRight Peak RSS | Playwright Peak RSS | RSS Ratio |');
        lines.push('| --- | ---: | ---: | ---: | ---: | ---: | ---: |');
        for (const [engine, entry] of comparisons) {
          const c = entry.comparison;
          lines.push(
            `| ${engine} | ${fmtSec(entry.playright.wallMs.median)} | ${fmtSec(entry.playwright.wallMs.median)} | ` +
              `**${c.speedupX.toFixed(2)}x** | ${fmtMb(entry.playright.peakRssMb.median)} | ` +
              `${fmtMb(entry.playwright.peakRssMb.median)} | ${c.rssReductionX ? `${c.rssReductionX.toFixed(2)}x` : '—'} |`
          );
        }
        lines.push('');
      }
    }
  }

  // Snapshot suite section
  if (report.suites.snapshot) {
    const s = report.suites.snapshot;
    lines.push('## Retina Snapshot Latency (`test_retina_snapshot_strict_35ms_budget`)');
    lines.push('');
    if (s.skipped) {
      lines.push(`_Skipped: ${s.reason}_`);
      lines.push('');
    } else {
      lines.push('| Metric | Budget | Status | Median | Min | Max | p95 |');
      lines.push('| --- | ---: | --- | ---: | ---: | ---: | ---: |');
      lines.push(
        `| 2560x1600 Retina SoM + WebP | <= ${s.budgetMs} ms | ${s.allPassed ? 'PASS' : 'FAIL'} | ` +
          `**${fmtMs(s.snapshotMs.median)}** | ${fmtMs(s.snapshotMs.min)} | ${fmtMs(s.snapshotMs.max)} | ${fmtMs(s.snapshotMs.p95)} |`
      );
      lines.push('');
    }
  }

  lines.push('---');
  lines.push('');
  lines.push('Reproduce locally:');
  lines.push('');
  lines.push('```bash');
  const reproArgs = [
    `--suite ${m.config.suite}`,
    `--runs ${m.config.runs}`,
    `--workers ${m.config.workers}`,
    `--engines ${m.config.engines}`,
    `--daemon-mode ${m.config.daemonMode}`,
  ];
  if (m.config.comparePlaywright) reproArgs.push('--compare-playwright');
  lines.push(`make build && node scripts/benchmark-release.mjs ${reproArgs.join(' ')}`);
  lines.push('```');
  lines.push('');
  lines.push('See [METHODOLOGY.md](./METHODOLOGY.md) for measurement details and caveats.');
  lines.push('');

  return lines.join('\n');
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

function writeOutputFile(filePath, content) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, content, 'utf8');
}

async function main() {
  const opts = parseCli(process.argv.slice(2));
  const metadata = collectMetadata(opts);

  printWarnings(metadata.warnings);

  if (opts.dryRun) {
    const plan = {
      dryRun: true,
      metadata: { ...metadata, _playwrightInstalled: undefined },
      plannedSuites: {
        realistic: opts.suite === 'realistic' || opts.suite === 'all' ? resolveEngineList(opts.engines) : [],
        snapshot: opts.suite === 'snapshot' || opts.suite === 'all',
      },
      outputs: {
        json: opts.outJson,
        md: opts.outMd,
      },
    };
    console.log(JSON.stringify(plan, null, 2));
    return;
  }

  let shuttingDown = false;
  for (const sig of ['SIGINT', 'SIGTERM']) {
    process.on(sig, () => {
      if (shuttingDown) return;
      shuttingDown = true;
      for (const pid of activeChildren) {
        terminatePidExact(pid);
      }
      if (activeRuntimeDir && activePlayrightBin) {
        safeExec(activePlayrightBin, ['daemon', 'stop'], {
          cwd: REPO_DIR,
          env: { ...process.env, PLAYRIGHT_RUNTIME_DIR: activeRuntimeDir },
        });
        try {
          fs.rmSync(activeRuntimeDir, { recursive: true, force: true });
        } catch {
          // best effort cleanup
        }
        activeRuntimeDir = null;
        activePlayrightBin = null;
      }
      process.exit(128 + (os.constants.signals[sig] ?? 15));
    });
  }

  const suites = {};
  if (opts.suite === 'realistic' || opts.suite === 'all') {
    suites.realistic = await runRealisticSuite(opts, metadata);
  }
  if (opts.suite === 'snapshot' || opts.suite === 'all') {
    suites.snapshot = await runSnapshotSuite(opts);
  }

  const cleanMetadata = { ...metadata };
  delete cleanMetadata._playwrightInstalled;

  const report = {
    metadata: cleanMetadata,
    suites,
  };

  const md = renderMarkdownReport(report);

  if (opts.outJson) {
    writeOutputFile(opts.outJson, JSON.stringify(report, null, 2) + '\n');
    console.error(`Wrote JSON report: ${opts.outJson}`);
  }
  if (opts.outMd) {
    writeOutputFile(opts.outMd, md);
    console.error(`Wrote Markdown report: ${opts.outMd}`);
  }
  if (!opts.outJson && !opts.outMd) {
    process.stdout.write(md);
  }

  // Exit non-zero if any executed suite had a failing run
  const realisticFailed =
    suites.realistic &&
    !suites.realistic.skipped &&
    Object.values(suites.realistic.engines).some(
      (e) => !e.playright.allPassed || (e.playwright && !e.playwright.skipped && !e.playwright.allPassed)
    );
  const snapshotFailed = suites.snapshot && !suites.snapshot.skipped && !suites.snapshot.allPassed;

  if (realisticFailed || snapshotFailed) {
    process.exitCode = 1;
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main().catch((err) => {
    console.error(`Fatal: ${err.message}`);
    process.exit(1);
  });
}
