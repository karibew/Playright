# Playwright runner compatibility

The harness runs all 66 cases in two Microsoft Playwright v1.56.1 suites, 32 in
[fixtures](https://github.com/microsoft/playwright/blob/v1.56.1/tests/playwright-test/fixtures.spec.ts)
and 34 in [hooks](https://github.com/microsoft/playwright/blob/v1.56.1/tests/playwright-test/hooks.spec.ts). These results cover runner behavior only.

## Run locally

Use Node 22.18+, npm, Bun and the usual PlayRight build environment. Have
chrome-headless-shell on PATH or set PLAYRIGHT_CHROME_PATH for the daemon.
From the repository root run

```sh
nice -n 19 cargo build -j 2 -p playright-cli
cd bench/upstream
npm ci --ignore-scripts --no-audit --no-fund
node --test report.test.mjs
nice -n 19 node run.mjs
```

Run `nice -n 19 node run.mjs hooks:19` to reproduce just the first hook case.
IDs use the upstream source file and opening line. Each run replaces
`test-results/compatibility.json`. The Linux CI job uploads it as
`runner-compatibility`.

## How to read the report

Each case runs in two fresh directories with one worker. The harness checks
SDK resolution, invokes each CLI, and forwards the upstream timeout, retry,
reporter and failure-limit options. It converts CommonJS helper imports to
ESM for both runners. The same outer assertions run against both reports.
A correctly reported intentional failure or skip can be a passing case.

The adapter strips terminal color, captures output and reads JSON results.
It compares exit codes and final attempt statuses in declaration order,
since Playwright groups nested suites separately. The retry case checks
earlier attempts through the original log assertions.

PlayRight reports some outcomes differently. The adapter recognizes timeout
messages and counts zero-duration skips after a failing beforeAll as tests
that did not run in suites without explicit skips. It records the worker
index in fixtures:526 and console output in fixtures:571 inside the local
test because those fields are absent from PlayRight's JSON. A configuration
rejection can happen before a JSON reporter starts. Other missing reports
are harness errors.

For each file, total counts top-level declarations starting with `test('`.
Unsupported means outside the adapter selection. Filtered means supported
but omitted on this run. Pass rate is passed / (passed + failed), excluding
unexpected case skips, upstream failures and harness errors. These exclusions
still fail CI. Only local failures listed in baseline.json are allowed.
Remove entries when fixed so future failures trigger CI.

## Refresh or extend

The generated cases.mjs includes Microsoft code under the adjacent LICENSE
and NOTICE. Normal runs use the checked-in copy. To change versions, run
`npm install --save-exact --ignore-scripts @playwright/test@VERSION` here.
Review the matching tag, check the expected counts in sync.mjs, then run
`node sync.mjs`. Review the generated diff before executing it. Update
the baseline version and map known failures to their new IDs by title.

The generator extracts top-level cases and removes one TypeScript non-null
assertion. Each current case uses one runInlineTest call and flat file names.
When changing the pin, check the case IDs in adapter.mjs and any new options
or fixture requirements. Run the tests and the full comparison again.
