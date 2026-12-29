import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { stripVTControlCharacters } from 'node:util';
import baseline from './baseline-page.json' with { type: 'json' };
import { startServer } from './server.mjs';

const MIN_UNFILTERED_TESTS = 45;
const RUN_TIMEOUT_MS = 240_000;

function normalizeFile(filePath) {
  return String(filePath || 'unknown')
    .replaceAll('\\', '/')
    .replace(/^\.?\//, '')
    .replace(/^specs\//, '');
}

function collectTests(suites, parentTitles = [], depth = 0) {
  const collected = [];
  if (!Array.isArray(suites)) return collected;

  for (const suite of suites) {
    const file = normalizeFile(suite.file || suite.title);
    const skipTitle = depth === 0 && (!suite.title || normalizeFile(suite.title) === file);
    const nextTitles = skipTitle ? parentTitles : [...parentTitles, suite.title];

    for (const spec of suite.specs ?? []) {
      const specFile = normalizeFile(spec.file || file);
      const titlePath = [...nextTitles, spec.title];
      const fullTitle = titlePath.join(' > ');
      const id = `${specFile}::${fullTitle}`;

      for (const testEntry of spec.tests ?? []) {
        const results = Array.isArray(testEntry.results) ? testEntry.results : [];
        const finalResult = results.length > 0 ? results[results.length - 1] : null;
        const rawStatus = finalResult?.status ?? 'didNotRun';
        const errorMessage =
          finalResult?.error?.message ??
          finalResult?.errors?.[0]?.message ??
          '';
        const status =
          rawStatus === 'failed' &&
          /^(?:Test|"(?:beforeAll|afterAll)" hook) timeout of \d+ms exceeded/.test(errorMessage)
            ? 'timedOut'
            : rawStatus;

        collected.push({
          id,
          category: specFile,
          title: fullTitle,
          status,
          outcome: testEntry.status ?? null,
          durationMs: finalResult?.duration ?? 0,
          errorMessage,
        });
      }
    }

    if (Array.isArray(suite.suites) && suite.suites.length > 0) {
      collected.push(...collectTests(suite.suites, nextTitles, depth + 1));
    }
  }
  return collected;
}

export function evaluateReport(report, baselineData, { filtered = false, minTests = MIN_UNFILTERED_TESTS } = {}) {
  const failuresMap = baselineData?.failures ?? {};
  const topErrors = Array.isArray(report?.errors) ? report.errors : [];
  const rows = collectTests(report?.suites ?? []);

  const categories = {};
  const regressions = [];

  for (const row of rows) {
    const bucket = (categories[row.category] ??= {
      total: 0,
      passed: 0,
      failed: 0,
      skipped: 0,
      timedOut: 0,
      other: 0,
      regressions: 0,
    });
    bucket.total++;
    if (row.status === 'passed') bucket.passed++;
    else if (row.status === 'failed') bucket.failed++;
    else if (row.status === 'skipped') bucket.skipped++;
    else if (row.status === 'timedOut') bucket.timedOut++;
    else bucket.other++;

    const allowedFailure =
      (row.status === 'failed' || row.status === 'timedOut') &&
      Object.hasOwn(failuresMap, row.id);

    // Skipped tests are NEVER allowed, and any failure outside baseline-page.json is a regression.
    row.regression = row.status !== 'passed' && !allowedFailure;
    if (allowedFailure) row.baselineFailure = failuresMap[row.id];
    if (row.regression) {
      bucket.regressions++;
      regressions.push(row);
    }
  }

  const seenIds = new Set();
  const duplicateIds = [];
  for (const row of rows) {
    if (seenIds.has(row.id)) duplicateIds.push(row.id);
    seenIds.add(row.id);
  }
  const staleBaselineIds = filtered
    ? []
    : Object.keys(failuresMap).filter((id) => {
        if (!seenIds.has(id)) return true;
        const match = rows.find((r) => r.id === id);
        return match?.status === 'passed';
      });

  const totals = {
    total: rows.length,
    passed: rows.filter((r) => r.status === 'passed').length,
    failed: rows.filter((r) => r.status === 'failed' || r.status === 'timedOut').length,
    skipped: rows.filter((r) => r.status === 'skipped').length,
    other: rows.filter((r) => !['passed', 'failed', 'timedOut', 'skipped'].includes(r.status)).length,
    regressions: regressions.length,
    topLevelErrors: topErrors.length,
  };

  const countViolation =
    rows.length === 0
      ? 'No tests were executed'
      : duplicateIds.length > 0
        ? `Duplicate test IDs detected: ${duplicateIds.join(', ')}`
        : !filtered && rows.length < minTests
          ? `Expected at least ${minTests} tests, but only ${rows.length} ran`
          : null;

  const ok =
    countViolation === null &&
    topErrors.length === 0 &&
    regressions.length === 0 &&
    staleBaselineIds.length === 0;

  return {
    version: baselineData?.version ?? '1.56.1',
    ok,
    countViolation,
    topErrors,
    staleBaselineIds,
    totals,
    categories,
    rows,
  };
}

function resolveCliBinary(repoRoot) {
  if (process.env.PLAYRIGHT_BIN) {
    return realpathSync(resolve(process.env.PLAYRIGHT_BIN));
  }
  const candidates = [
    join(repoRoot, 'target/debug/playright'),
    join(repoRoot, 'target/release/playright'),
  ];
  for (const candidate of candidates) {
    if (existsSync(candidate)) return realpathSync(candidate);
  }
  throw new Error(
    `PlayRight CLI binary not found. Build it first with: nice -n 19 cargo build -j 2 -p playright-cli`
  );
}

const VALUE_FLAGS = new Set([
  '--browser',
  '--project',
  '--timeout',
  '--retries',
  '--repeat-each',
  '--shard',
  '--grep',
  '--grep-invert',
  '-g',
  '--config',
  '-c',
  '--output',
]);

const FILTER_FLAGS = new Set(['--grep', '--grep-invert', '-g', '--project', '--shard']);

export function parseCliArgs(argv, env = process.env) {
  let workers = '2';
  const envWorkers = env.UPSTREAM_PAGE_WORKERS?.trim();
  if (envWorkers) {
    if (!/^[1-9]\d*$/.test(envWorkers)) {
      throw new Error(`Invalid UPSTREAM_PAGE_WORKERS value: ${envWorkers}`);
    }
    workers = envWorkers;
  }
  const extraArgs = [];
  let filtered = false;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg.startsWith('--workers=')) {
      const val = arg.slice('--workers='.length).trim();
      if (!/^[1-9]\d*$/.test(val)) throw new Error(`Invalid --workers value: ${arg}`);
      workers = val;
      continue;
    }
    if (arg === '--workers') {
      const val = (argv[++i] ?? '').trim();
      if (!/^[1-9]\d*$/.test(val)) throw new Error(`Invalid --workers value: ${val || '(missing)'}`);
      workers = val;
      continue;
    }
    if (arg.includes('=')) {
      const flag = arg.slice(0, arg.indexOf('='));
      if (FILTER_FLAGS.has(flag)) filtered = true;
      extraArgs.push(arg);
      continue;
    }
    if (VALUE_FLAGS.has(arg)) {
      if (FILTER_FLAGS.has(arg)) filtered = true;
      extraArgs.push(arg);
      if (i + 1 < argv.length) extraArgs.push(argv[++i]);
      continue;
    }
    if (!arg.startsWith('-')) {
      filtered = true;
    }
    extraArgs.push(arg);
  }

  return { workers, extraArgs, filtered };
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

    const timer =
      timeout > 0
        ? setTimeout(() => {
            timedOut = true;
            try {
              proc.kill('SIGKILL');
            } catch {
              // Ignore if already exited
            }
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

async function main() {
  if (!baseline || typeof baseline.version !== 'string' || typeof baseline.failures !== 'object' || baseline.failures === null) {
    throw new Error('Invalid baseline-page.json format');
  }

  const pageDir = import.meta.dirname;
  const repoRoot = resolve(pageDir, '../../..');
  const cli = resolveCliBinary(repoRoot);
  const sdkDir = join(repoRoot, 'packages/test');
  const { workers, extraArgs, filtered } = parseCliArgs(process.argv.slice(2));

  const work = mkdtempSync(join(tmpdir(), 'pr-p-'));
  const runtimeDir = join(work, 'rt');
  const snapshotDir = join(work, 'snapshots');
  const reportPath = join(work, 'report.json');

  const env = {
    ...process.env,
    PLAYRIGHT_RUNTIME_DIR: runtimeDir,
    PLAYRIGHT_TEST_PKG_DIR: sdkDir,
    PAGE_CONFORMANCE_SNAPSHOT_DIR: snapshotDir,
    PLAYWRIGHT_JSON_OUTPUT_NAME: reportPath,
    FORCE_COLOR: '0',
  };
  delete env.PLAYRIGHT_REMOTE;
  delete env.NO_COLOR;
  delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;

  try {
    const srv = await startServer({ host: '127.0.0.1', port: 0 });
    env.PAGE_CONFORMANCE_BASE_URL = srv.url;

    let child;
    try {
      const args = ['test', `--workers=${workers}`, '--reporter=json', ...extraArgs];
      child = await spawnAsync(cli, args, {
        cwd: pageDir,
        env,
        timeout: RUN_TIMEOUT_MS,
      });
    } finally {
      try {
        await srv.close();
      } finally {
        spawnSync(cli, ['daemon', 'stop'], { env, cwd: work, timeout: 10_000 });
      }
    }

    if (child.error) throw child.error;

    const combinedOutput = stripVTControlCharacters(`${child.stdout || ''}\n${child.stderr || ''}`).trim();
    if (!existsSync(reportPath)) {
      throw new Error(
        `Missing JSON report (exit=${child.status}):\n${combinedOutput.slice(-2000)}`
      );
    }

    const rawReport = JSON.parse(readFileSync(reportPath, 'utf8'));
    const summary = evaluateReport(rawReport, baseline, { filtered });

    const outDir = join(pageDir, 'test-results');
    mkdirSync(outDir, { recursive: true });
    writeFileSync(
      join(outDir, 'page-conformance.json'),
      JSON.stringify({ ...summary, exitCode: child.status }, null, 2) + '\n'
    );

    console.table(summary.categories);
    console.log(
      `Page conformance (Playwright v${summary.version}): ` +
        `${summary.totals.passed}/${summary.totals.total} passed, ` +
        `${summary.totals.failed} failed, ${summary.totals.skipped} skipped, ` +
        `${summary.totals.regressions} regressions`
    );

    if (summary.countViolation) {
      console.error(`ERROR: ${summary.countViolation}`);
    }
    if (summary.topErrors.length > 0) {
      console.error('Top-level runner errors:', summary.topErrors);
    }
    if (summary.staleBaselineIds.length > 0) {
      console.error('Stale baseline-page.json entries (remove once fixed):', summary.staleBaselineIds);
    }
    for (const row of summary.rows.filter((r) => r.regression)) {
      console.error(`REGRESSION [${row.status}] ${row.id}`);
      if (row.errorMessage) console.error(`  ${row.errorMessage.split('\n')[0]}`);
    }

    const allowedFailureCount = summary.rows.filter((r) => r.baselineFailure).length;
    if (!summary.ok || (child.status !== 0 && allowedFailureCount === 0)) {
      process.exitCode = 1;
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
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
