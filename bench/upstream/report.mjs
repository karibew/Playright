export function summarize(rows, failures, cases) {
  const features = {};
  for (const row of rows) {
    const { feature, total, status, id } = row;
    const counts = features[feature] ??= {
      total, selected: 0, passed: 0, failed: 0, skipped: 0, upstreamFailed: 0, error: 0,
    };
    counts.selected++;
    counts[status]++;
    row.regression = status !== 'passed' && !(status === 'failed' && Object.hasOwn(failures, id));
    if (Object.hasOwn(failures, id)) row.baselineFailure = failures[id];
  }
  for (const [name, counts] of Object.entries(features)) {
    const supported = cases.filter(([feature]) => feature === name).length;
    counts.unsupported = counts.total - supported;
    counts.filtered = supported - counts.selected;
    counts.comparable = counts.passed + counts.failed;
    counts.passRate = counts.comparable ? counts.passed / counts.comparable : null;
  }
  return { features, rows };
}
