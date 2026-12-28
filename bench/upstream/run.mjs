import { stripVTControlCharacters } from 'node:util';
import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { localReport, upstreamReport, prepareSource, finalStatuses } from './adapter.mjs';
import { summarize } from './report.mjs';
import baseline from './baseline.json' with { type: 'json' };
import { cases, version } from './cases.mjs';

const root = resolve(import.meta.dirname, '../..');
const cli = realpathSync(join(root, 'target/debug/playright'));
const require = createRequire(import.meta.url);
if (baseline.version !== version || require('@playwright/test/package.json').version !== version) throw Error('Run npm ci or regenerate cases');
const ids = cases.map(([feature, line]) => feature + ':' + line);
if (new Set(ids).size !== ids.length || Object.keys(baseline.failures).some(id => !ids.includes(id)))
  throw Error('Check case IDs and baseline');
const selected = cases.filter(([feature, line]) => !process.argv[2] || process.argv[2] === feature + ':' + line);
if (!selected.length) throw Error('Unknown case ID');
const work = mkdtempSync(join(tmpdir(), 'pr-'));
const env = { ...process.env, PLAYRIGHT_RUNTIME_DIR: join(work, 'runtime'), FORCE_COLOR: '0' };
delete env.PLAYRIGHT_REMOTE;
delete env.NO_COLOR;
delete env.PLAYRIGHT_TEST_PKG_DIR;
delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;
delete env.PLAYWRIGHT_JSON_OUTPUT_NAME;

function runInlineTest(local, id, files, { reporter = 'list', ...options } = {}) {
  const cwd = mkdtempSync(join(work, 'suite-'));
  const name = local ? '@crewkit/playright' : '@playwright/test';
  const sdk = local ? join(root, 'packages/test') : join(import.meta.dirname, 'node_modules', name);
  mkdirSync(join(cwd, 'node_modules', name.split('/')[0]), { recursive: true });
  symlinkSync(sdk, join(cwd, 'node_modules', name), 'dir');
  if (createRequire(join(cwd, 'test.js')).resolve(name) !== realpathSync(join(sdk, local ? 'dist/index.js' : 'index.js')))
    throw Error('Unexpected SDK resolution');
  for (const [file, source] of Object.entries(files)) {
    writeFileSync(join(cwd, file), prepareSource(source, name, id));
  }
  const json = join(cwd, 'report.json');
  const args = local ? [] : [require.resolve('@playwright/test/cli')];
  args.push('test', local && reporter === 'list' ? '--reporter=json' : '--reporter=' + reporter + ',json');
  for (const [key, value] of Object.entries({ workers: 1, ...options })) args.push('--' + key + '=' + value);
  const child = spawnSync(local ? cli : process.execPath, args, {
    cwd, env: { ...env, ...(local && { PLAYRIGHT_TEST_PKG_DIR: sdk }), [local ? 'PLAYWRIGHT_JSON_OUTPUT_NAME' : 'PLAYWRIGHT_JSON_OUTPUT_FILE']: json },
    encoding: 'utf8', timeout: 60000,
  });
  if (child.error) throw child.error;
  const text = stripVTControlCharacters(child.stdout + child.stderr);
  // A configuration error can end the process before reporters are installed.
  const configFailure = 'playwright.config.ts' in files && child.status === 1 &&
    (text.includes('invalid config JSON') || text.includes('beforeAll'));
  if (!existsSync(json) && !configFailure)
    throw Error('Missing JSON report: ' + text.slice(-1200));
  const report = existsSync(json) ? JSON.parse(readFileSync(json, 'utf8')) : {};
  const run = local ? localReport(report.tests ?? [], text, files) : upstreamReport(report.suites ?? [], text);
  return {
    ...run, exitCode: child.status,
    outputLines: run.output.split('\n').filter(line => line.startsWith('%%')).map(line => line.slice(2).trim()),
  };
}

async function check(local, id, test, reference) {
  let run;
  try {
    const artifacts = mkdtempSync(join(work, 'artifacts-'));
    await test({ runInlineTest(files, options) { return run = runInlineTest(local, id, files, options); } },
      { outputPath: file => join(artifacts, file) });
    if (!run) throw Error('Case did not invoke runner');
  } catch (e) {
    if (!run) return { status: 'error', message: e.message };
    run.message = e.message;
  }

  // Some outer assertions inspect only the first result. Compare every inner
  // outcome, including the second test that checks the hook lifecycle.
  const statuses = finalStatuses(run.results);
  const details = { statuses, exitCode: run.exitCode, output: run.output, message: run.message };
  if (reference?.status === 'passed') {
    if (!run.message && run.skipped > reference.statuses.filter(s => s === 'skipped').length)
      return { status: 'skipped', ...details };
    if (run.exitCode !== reference.exitCode || statuses.join() !== reference.statuses.join())
      return { status: 'failed', ...details };
  }
  return { status: run.message ? 'failed' : 'passed', ...details };
}

const rows = [];
try {
  for (const [feature, line, total, title, test] of selected) {
    const id = feature + ':' + line;
    const upstream = await check(false, id, test);
    const local = await check(true, id, test, upstream);
    const status = upstream.status === 'failed' ? 'upstreamFailed'
      : upstream.status === 'passed' ? local.status : upstream.status;
    rows.push({ id, feature, total, title, status, upstream, local });
    console.log(id, status, title);
    if (status !== 'passed') console.log(upstream.message ?? local.message ?? local.output);
  }
} finally {
  spawnSync(cli, ['daemon', 'stop'], { env, cwd: work, timeout: 10000 });
  rmSync(work, { recursive: true, force: true });
}

const report = summarize(rows, baseline.failures, cases);
console.table(report.features);
const out = join(import.meta.dirname, 'test-results');
mkdirSync(out, { recursive: true });
writeFileSync(join(out, 'compatibility.json'), JSON.stringify({ version, ...report }, null, 2) + '\n');
if (rows.some(row => row.regression)) process.exitCode = 1;
