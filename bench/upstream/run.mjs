import { stripVTControlCharacters } from 'node:util';
import { spawn } from 'node:child_process';
import { existsSync, readFileSync, readdirSync, mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';
import { localReport, upstreamReport, prepareSource, finalStatuses } from './adapter.mjs';
import { summarize } from './report.mjs';
import baseline from './baseline.json' with { type: 'json' };

const DEFAULT_CONCURRENCY = 4;
const MIN_CONCURRENCY = 1;
const MAX_CONCURRENCY = 8;
const CASE_TIMEOUT_MS = 60_000;
const DAEMON_STOP_TIMEOUT_MS = 10_000;

function clampConcurrency(value, source) {
  if (!/^[1-9]\d*$/.test(value)) {
    throw new Error(`Invalid ${source} value: ${value}`);
  }
  return Math.max(MIN_CONCURRENCY, Math.min(MAX_CONCURRENCY, Number(value)));
}

export function parseCliArgs(argv, env = process.env) {
  let concurrency = DEFAULT_CONCURRENCY;
  const envConcurrency = env.UPSTREAM_CONCURRENCY?.trim();
  if (envConcurrency) {
    concurrency = clampConcurrency(envConcurrency, 'UPSTREAM_CONCURRENCY');
  }
  let caseId = null;
  let help = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--help' || arg === '-h') {
      help = true;
      continue;
    }
    if (arg.startsWith('--concurrency=')) {
      concurrency = clampConcurrency(arg.slice('--concurrency='.length).trim(), '--concurrency');
      continue;
    }
    if (arg === '--concurrency') {
      const val = (argv[++i] ?? '').trim();
      concurrency = clampConcurrency(val, '--concurrency');
      continue;
    }
    if (arg.startsWith('-')) {
      throw new Error(`Unknown option: ${arg}`);
    }
    if (caseId !== null) {
      throw new Error(`Unexpected extra argument: ${arg}`);
    }
    caseId = arg;
  }

  return { concurrency, caseId, help };
}

function spawnAsync(cmd, args, { cwd, env, timeout }) {
  return new Promise((resolvePromise) => {
    const proc = spawn(cmd, args, {
      cwd,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    let timedOut = false;
    let settled = false;
    let killTimer = null;

    const timer =
      timeout > 0
        ? setTimeout(() => {
            timedOut = true;
            try {
              proc.kill('SIGTERM');
            } catch {
              // Ignore if already exited
            }
            killTimer = setTimeout(() => {
              try {
                proc.kill('SIGKILL');
              } catch {
                // Ignore if already exited
              }
            }, 2000);
            killTimer.unref?.();
          }, timeout)
        : null;

    proc.stdout?.setEncoding('utf8');
    proc.stdout?.on('data', (chunk) => {
      stdout += chunk;
    });
    proc.stderr?.setEncoding('utf8');
    proc.stderr?.on('data', (chunk) => {
      stderr += chunk;
    });

    const finish = (result) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      resolvePromise(result);
    };

    proc.on('error', (err) => {
      finish({ status: null, signal: null, stdout, stderr, error: err });
    });
    proc.on('close', (code, signal) => {
      const error = timedOut
        ? Object.assign(new Error(`Command timed out after ${timeout}ms: ${cmd} ${args.join(' ')}`), {
            code: 'ETIMEDOUT',
          })
        : null;
      finish({ status: code, signal, stdout, stderr, error });
    });
  });
}

// Schedule timeout-heavy cases first (LPT) to avoid long-tail stalls while keeping
// `rows` and console output strictly in deterministic `selected` order.
function casePriority(id, testFn) {
  if (id === 'hooks:724') return 3;
  const src = testFn.toString();
  if (/setTimeout\s*\(\s*[^,]+,\s*[1-9]\d{3}/.test(src)) return 2;
  if (/timeout\s*:/.test(src)) return 1;
  return 0;
}

export function evaluateCase(outcome, reference) {
  if (outcome.errorOnly) return { status: 'error', message: outcome.message };
  const { run, statuses, details } = outcome;
  if (reference?.status === 'passed') {
    if (!run.message && run.skipped > reference.statuses.filter(s => s === 'skipped').length)
      return { status: 'skipped', ...details };
    if (run.exitCode !== reference.exitCode || statuses.join() !== reference.statuses.join())
      return { status: 'failed', ...details };
  }
  return { status: run.message ? 'failed' : 'passed', ...details };
}

async function main() {
  const { concurrency, caseId, help } = parseCliArgs(process.argv.slice(2));
  if (help) {
    console.log('usage: node bench/upstream/run.mjs [--concurrency=N] [feature:line]');
    return;
  }

  const { cases, version } = await import('./cases.mjs');
  const root = resolve(import.meta.dirname, '../..');
  const cli = realpathSync(process.env.PLAYRIGHT_BIN ? resolve(process.env.PLAYRIGHT_BIN) : join(root, 'target/debug/playright'));
  const require = createRequire(import.meta.url);
  if (baseline.version !== version || require('@playwright/test/package.json').version !== version)
    throw Error('Run npm ci or regenerate cases');
  const ids = cases.map(([feature, line]) => feature + ':' + line);
  if (new Set(ids).size !== ids.length || Object.keys(baseline.failures).some(id => !ids.includes(id)))
    throw Error('Check case IDs and baseline');
  const selected = cases.filter(([feature, line]) => !caseId || caseId === feature + ':' + line);
  if (!selected.length) throw Error('Unknown case ID');

  const work = mkdtempSync(join(tmpdir(), 'pr-'));
  const baseEnv = { ...process.env, FORCE_COLOR: '0' };
  delete baseEnv.PLAYRIGHT_RUNTIME_DIR;
  delete baseEnv.PLAYRIGHT_REMOTE;
  delete baseEnv.NO_COLOR;
  delete baseEnv.PLAYRIGHT_TEST_PKG_DIR;
  delete baseEnv.PLAYWRIGHT_JSON_OUTPUT_FILE;
  delete baseEnv.PLAYWRIGHT_JSON_OUTPUT_NAME;

  const playwrightCli = require.resolve('@playwright/test/cli');
  const localSdk = join(root, 'packages/test');
  const upstreamSdk = join(import.meta.dirname, 'node_modules', '@playwright/test');
  const localSdkRealEntry = realpathSync(join(localSdk, 'dist/index.js'));
  const upstreamSdkRealEntry = realpathSync(join(upstreamSdk, 'index.js'));

  async function runInlineTest(local, id, files, { reporter = 'list', ...options } = {}) {
    const cwd = mkdtempSync(join(work, 's-'));
    const name = local ? '@crewkit/playright' : '@playwright/test';
    const sdk = local ? localSdk : upstreamSdk;
    const expectedEntry = local ? localSdkRealEntry : upstreamSdkRealEntry;
    mkdirSync(join(cwd, 'node_modules', name.split('/')[0]), { recursive: true });
    symlinkSync(sdk, join(cwd, 'node_modules', name), 'dir');
    if (createRequire(join(cwd, 'test.js')).resolve(name) !== expectedEntry)
      throw Error('Unexpected SDK resolution');
    for (const [file, source] of Object.entries(files)) {
      writeFileSync(join(cwd, file), prepareSource(source, name, id));
    }
    const json = join(cwd, 'report.json');
    const args = local ? [] : [playwrightCli];
    args.push('test', local && reporter === 'list' ? '--reporter=json' : '--reporter=' + reporter + ',json');
    for (const [key, value] of Object.entries({ workers: 1, ...options })) args.push('--' + key + '=' + value);

    const runtimeDir = local ? join(cwd, 'rt') : null;
    const childEnv = {
      ...baseEnv,
      ...(local && { PLAYRIGHT_RUNTIME_DIR: runtimeDir, PLAYRIGHT_TEST_PKG_DIR: sdk }),
      [local ? 'PLAYWRIGHT_JSON_OUTPUT_NAME' : 'PLAYWRIGHT_JSON_OUTPUT_FILE']: json,
    };

    try {
      const child = await spawnAsync(local ? cli : process.execPath, args, {
        cwd, env: childEnv, timeout: CASE_TIMEOUT_MS,
      });
      if (child.error) throw child.error;
      const text = stripVTControlCharacters(child.stdout + child.stderr);
      // A configuration error can end the process before reporters are installed.
      const configFailure = 'playwright.config.ts' in files && child.status === 1 &&
        (text.includes('invalid config JSON') || text.includes('beforeAll'));
      if (!existsSync(json) && !configFailure)
        throw Error('Missing JSON report: ' + text.slice(-1200));
      const report = existsSync(json) ? JSON.parse(readFileSync(json, 'utf8')) : {};
      const run = local ? localReport(report, text, files) : upstreamReport(report.suites ?? [], text);
      return {
        ...run, exitCode: child.status,
        outputLines: run.output.split('\n').filter(line => line.startsWith('%%')).map(line => line.slice(2).trim()),
      };
    } finally {
      if (runtimeDir && existsSync(runtimeDir) && readdirSync(runtimeDir).length > 0) {
        await spawnAsync(cli, ['daemon', 'stop'], { env: childEnv, cwd, timeout: DAEMON_STOP_TIMEOUT_MS });
      }
    }
  }

  async function executeCase(local, id, test) {
    let run;
    try {
      const artifacts = mkdtempSync(join(work, 'a-'));
      await test(
        {
          async runInlineTest(files, options) {
            return (run = await runInlineTest(local, id, files, options));
          },
        },
        { outputPath: file => join(artifacts, file) },
      );
      if (!run) throw Error('Case did not invoke runner');
    } catch (e) {
      if (!run) return { errorOnly: true, message: e.message };
      run.message = e.message;
    }

    // Some outer assertions inspect only the first result. Compare every inner
    // outcome, including the second test that checks the hook lifecycle.
    const statuses = finalStatuses(run.results);
    const details = { statuses, exitCode: run.exitCode, output: run.output, message: run.message };
    return { errorOnly: false, run, statuses, details };
  }

  const rows = new Array(selected.length);
  const schedule = selected
    .map((entry, index) => ({
      entry,
      index,
      priority: casePriority(entry[0] + ':' + entry[1], entry[4]),
    }))
    .sort((a, b) => b.priority - a.priority || a.index - b.index);

  let nextToLog = 0;
  const flushLogs = () => {
    while (nextToLog < rows.length && rows[nextToLog]) {
      const row = rows[nextToLog++];
      console.log(row.id, row.status, row.title);
      if (row.status !== 'passed') console.log(row.upstream.message ?? row.local.message ?? row.local.output);
    }
  };

  try {
    let cursor = 0;
    const workerCount = Math.min(concurrency, schedule.length);
    await Promise.all(
      Array.from({ length: workerCount }, async () => {
        while (cursor < schedule.length) {
          const { entry, index } = schedule[cursor++];
          const [feature, line, total, title, test] = entry;
          const id = feature + ':' + line;
          const [upstreamOutcome, localOutcome] = await Promise.all([
            executeCase(false, id, test),
            executeCase(true, id, test),
          ]);
          const upstream = evaluateCase(upstreamOutcome);
          const local = evaluateCase(localOutcome, upstream);
          const status = upstream.status === 'failed' ? 'upstreamFailed'
            : upstream.status === 'passed' ? local.status : upstream.status;
          rows[index] = { id, feature, total, title, status, upstream, local };
          flushLogs();
        }
      }),
    );
  } finally {
    rmSync(work, { recursive: true, force: true });
  }

  const report = summarize(rows, baseline.failures, cases);
  console.table(report.features);
  const out = join(import.meta.dirname, 'test-results');
  mkdirSync(out, { recursive: true });
  writeFileSync(join(out, 'compatibility.json'), JSON.stringify({ version, ...report }, null, 2) + '\n');
  if (rows.some(row => row.regression)) process.exitCode = 1;
}

function isDirectExecution() {
  if (!process.argv[1]) return false;
  try {
    return (
      pathToFileURL(realpathSync(process.argv[1])).href ===
      pathToFileURL(realpathSync(fileURLToPath(import.meta.url))).href
    );
  } catch {
    return pathToFileURL(resolve(process.argv[1])).href === import.meta.url;
  }
}

if (isDirectExecution()) {
  await main();
}
