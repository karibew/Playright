// Only these two cases inspect fields missing from PlayRight's JSON reporter.
// Record values where the test actually runs, including its assigned worker.
const marker = '__upstream_observation__';

export function prepareSource(source, name, id) {
  let code = source.replaceAll("'@playwright/test'", "'" + name + "'")
    .replace("const { test, expect } = require('./helper');", "import { test, expect } from './helper.ts';")
    .replace("const { test, expect } = require('./worker.js');", "import { test, expect } from './worker.js';")
    .replace("const { test: base, expect } = require('" + name + "');", "import { test as base, expect } from '" + name + "';")
    .replace('module.exports = { test, expect };', 'export { test, expect };');

  if (name === '@crewkit/playright') {
    if (id === 'fixtures:526') {
      code = code.replace(/(test[12]\('test [12]', async \(\{[^}]+\}\) => \{)/g,
        '$1 console.log("' + marker + '" + JSON.stringify({ workerIndex: Number(process.env.TEST_WORKER_INDEX) }));');
    }
    if (id === 'fixtures:571') {
      code = code.replace('console.log(bar);',
        'console.log("' + marker + '" + JSON.stringify({ stdout: [{ text: String(bar) }] }));');
    }
  }
  return code;
}

export function localReport(reportOrTests, text, files = {}) {
  const observations = [];
  const output = text.split('\n').filter(line => {
    if (!line.startsWith(marker)) return true;
    observations.push(JSON.parse(line.slice(marker.length)));
    return false;
  }).join('\n');
  let rawResults;
  if (Array.isArray(reportOrTests)) {
    rawResults = reportOrTests;
  } else if (Array.isArray(reportOrTests?.suites)) {
    rawResults = flatten(reportOrTests.suites).map(r => ({
      ...r,
      errorMessage: r.error?.message ?? r.errors?.[0]?.message ?? '',
      durationMs: r.duration ?? 0,
    }));
  } else {
    rawResults = reportOrTests?.tests ?? [];
  }
  const results = rawResults.map((r, index) => ({
    ...r,
    status: r.status === 'failed' && /^(?:Test|"(?:beforeAll|afterAll)" hook) timeout of \d+ms exceeded/.test(r.errorMessage ?? '')
      ? 'timedOut' : r.status,
    error: { message: r.errorMessage ?? '' },
    ...observations[index],
  }));
  const count = status => results.filter(r => r.status === status).length;
  const flaky = results.filter(r => r.status === 'passed' && r.retry > 0).length;
  // PlayRight marks tests blocked by beforeAll as zero-duration skips.
  // These inline suites never mix explicit skips with blocked tests.
  const blocked = results.filter((r, i) => {
    if (r.status !== 'skipped' || (r.durationMs ?? r.duration ?? 0) !== 0) return false;
    const fileKey = (r.file ?? '').split('/').at(-1);
    const source = files[fileKey] ?? '';
    return source.includes('test.beforeAll(') && !source.includes('.skip(') &&
      results.slice(0, i).some(other => other.file === r.file && ['failed', 'timedOut'].includes(other.status));
  }).length;
  return {
    results, output: output + '\n' + results.map(r => r.errorMessage ?? '').join('\n'),
    passed: count('passed') - flaky, flaky,
    failed: count('failed') + count('timedOut'),
    skipped: count('skipped') - blocked, didNotRun: count('interrupted') + blocked +
      Number(text.match(/^(\d+) did not run$/m)?.[1] ?? 0),
  };
}

function flatten(suites) {
  return suites.flatMap(s => [
    ...s.specs.flatMap(spec => spec.tests.flatMap(t => t.results.map((result, i) => ({ ...result, file: spec.file ?? s.file, line: spec.line, superseded: i < t.results.length - 1 })))),
    ...flatten(s.suites ?? []),
  ]);
}

export function upstreamReport(suites, output) {
  const summary = key => Number(output.match(new RegExp('(\\d+) ' + key))?.[1] ?? 0);
  return {
    results: flatten(suites), output,
    passed: summary('passed'), skipped: summary('skipped'), failed: summary('failed'),
    flaky: summary('flaky'), didNotRun: summary('did not run'),
  };
}

// Playwright groups nested suites after top-level tests and reports each
// retry. PlayRight emits final outcomes in execution order. Compare the
// last attempt in declaration order without changing the outer assertions.
export function finalStatuses(results) {
  return results.filter(r => !r.superseded)
    .sort((a, b) => a.line - b.line).map(r => r.status);
}
