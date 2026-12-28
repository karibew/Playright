import assert from 'node:assert/strict';
import test from 'node:test';
import { summarize } from './report.mjs';
import { cases } from './cases.mjs';
import { finalStatuses, localReport, prepareSource, upstreamReport } from './adapter.mjs';

test('only comparable cases count towards parity and only known failures are allowed', () => {
  const rows = ['passed', 'failed', 'failed', 'error', 'skipped', 'upstreamFailed']
    .map((status, id) => ({ feature: 'hooks', total: 10, id, status }));
  const report = summarize(rows, { 1: 'known', 3: 'previously failed' }, rows.map(() => ['hooks']));
  assert.deepEqual(report.features.hooks, {
    total: 10, selected: 6, unsupported: 4, filtered: 0, comparable: 3, passed: 1, failed: 2,
    skipped: 1, upstreamFailed: 1, error: 1, passRate: 1 / 3,
  });
  assert.deepEqual(report.rows.map(r => r.regression), [false, false, true, true, true, true]);
});

test('no comparable cases has no pass rate', () => {
  const { features } = summarize([{ feature: 'hooks', total: 1, status: 'error' }], {}, [['hooks']]);
  assert.equal(features.hooks.passRate, null);
});

test('both pinned suites are fully registered with stable IDs', () => {
  assert.equal(new Set(cases.map(([feature, line]) => feature + ':' + line)).size, 66);
  for (const [name, count] of [['fixtures', 32], ['hooks', 34]]) {
    const suite = cases.filter(([feature]) => feature === name);
    assert.equal(suite.length, count);
    assert.ok(suite.every(([, , total, title, test]) => total === count && title && typeof test === 'function'));
  }
});

test('compare nested suites and retries in source order without changing raw results', () => {
  const spec = (line, ...statuses) => ({
    line, tests: [{ results: statuses.map((status, retry) => ({ status, retry })) }],
  });
  const report = upstreamReport([{
    specs: [spec(9, 'passed')],
    suites: [{ specs: [spec(4, 'failed', 'passed'), spec(6, 'skipped')] }],
  }], '1 passed\n1 flaky\n1 did not run');
  assert.deepEqual(finalStatuses(report.results), ['passed', 'skipped', 'passed']);
  assert.equal(report.results.length, 4);
  assert.equal(report.flaky, 1);
  assert.equal(report.didNotRun, 1);
});

test('separate beforeAll fallout, timeouts, retries and explicit skips', () => {
  const report = localReport([
    { file: 'a.js', status: 'failed', errorMessage: 'Test timeout of 1000ms exceeded.' },
    { file: 'a.js', status: 'skipped', durationMs: 0 },
    { file: 'b.js', status: 'skipped', durationMs: 0 },
    { file: 'c.js', status: 'passed', retry: 1 },
  ], '', { 'a.js': 'test.beforeAll(() => {})', 'b.js': 'test.skip()' });
  assert.equal(report.failed, 1);
  assert.equal(report.results[0].status, 'timedOut');
  assert.equal(report.didNotRun, 1);
  assert.equal(report.skipped, 1);
  assert.equal(report.flaky, 1);
  assert.equal(report.passed, 0);
});

test('read observed worker and stdout values without leaking markers to output', () => {
  const source = prepareSource("test1('test 1', async ({foo}) => { });", '@crewkit/playright', 'fixtures:526');
  assert.match(source, /process.env.TEST_WORKER_INDEX/);
  const text = 'hello\n__upstream_observation__{"workerIndex":4}\n__upstream_observation__{"stdout":[{"text":"bar"}]}';
  const report = localReport([{ status: 'passed' }, { status: 'passed' }], text);
  assert.equal(report.results[0].workerIndex, 4);
  assert.equal(report.results[1].stdout[0].text, 'bar');
  assert.equal(report.output.trim(), 'hello');
});

test('suite hook timeouts retain timeout status and a retried local test keeps its neighbor', () => {
  const report = localReport([
    { line: 2, status: 'failed', errorMessage: '"beforeAll" hook timeout of 1000ms exceeded.' },
    { line: 4, status: 'passed', retry: 1 },
    { line: 6, status: 'failed', errorMessage: '"afterAll" hook timeout of 1500ms exceeded.' },
  ], '1 did not run\n');
  assert.deepEqual(finalStatuses(report.results), ['timedOut', 'passed', 'timedOut']);
  assert.equal(report.didNotRun, 1);
});
