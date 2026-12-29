//! End-to-end Bun + Node runner acceptance tests for PlayRight v1.8.0 Track 2 (`T2-1` & `T2-2`):
//! 1. `T2-1`: Zero-edit bare `'playwright'`, `'playwright/test'`, `'playwright-core'`, and
//!    `'@playwright/test/reporter'` imports (both ESM `import` + TypeScript types and CJS
//!    `require`) + `browser.newContext({ ...devices['Pixel 5'] })` in an isolated temp directory
//!    outside the repo with zero `playwright` installed.
//! 2. `T2-2` (`projects[].teardown`):
//!    - Case A: `setup -> app (failing) -> cleanup` in exact order (`cleanup` writes sentinel).
//!    - Case B: `setup (failing) -> app skipped -> cleanup STILL runs` (sentinel still written).
//!    - Case C: `--project=app` pulls in BOTH `setup` and `cleanup` (excluding unrelated projects).
//! 3. `T2-2` (config parity):
//!    - Per-project `retries`, `timeout`, `testDir`, and `outputDir` overrides end-to-end.
//!    - Array `globalSetup: ['./g1.mjs', './g2.mjs']` and `globalTeardown: ['./t1.mjs', './t2.mjs']`
//!      in order, with returned setup teardowns running in reverse order.
//!    - `{ tag: '@smoke' }` on a test whose title contains no `@` matched by `--grep @smoke` and
//!      excluded by `--grep-invert @smoke`.

use std::path::Path;

use serde_json::Value;

use crate::common::{respond, start_http_server, RunnerEnv};

const RUNTIMES: &[&str] = &["bun", "node"];

/// False-pass guard: prove the temp project sits outside the repo with zero `playwright` packages
/// resolvable from any ancestor `node_modules`.
fn assert_no_playwright_in_ancestors(dir: &Path) {
    let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    for anc in canon.ancestors() {
        for rel in [
            "node_modules/playwright",
            "node_modules/@playwright/test",
            "node_modules/playwright-core",
        ] {
            assert!(
                !anc.join(rel).exists(),
                "isolated temp dir {} must not have ancestor {}",
                canon.display(),
                anc.join(rel).display()
            );
        }
    }
}

fn find_project_result<'a>(report: &'a Value, project: &str) -> &'a Value {
    report["tests"]
        .as_array()
        .expect("report.tests array")
        .iter()
        .find(|t| t["projectName"] == project)
        .unwrap_or_else(|| panic!("no result for project {project:?} in {report:#}"))
}

fn read_nonempty_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()))
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn find_file_recursively(dir: &Path, filename: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_name().and_then(|n| n.to_str()) == Some(filename) {
            return true;
        }
        if p.is_dir() && find_file_recursively(&p, filename) {
            return true;
        }
    }
    false
}

#[test]
fn t2_1_zero_edit_imports_and_devices_preset_bun_and_node() {
    let env = RunnerEnv::with_shared_daemon("pr-v180-t21", "imports");
    assert_no_playwright_in_ancestors(&env.project_dir);

    let base = start_http_server(|socket, req| {
        if req.path == "/echo-ua" {
            let ua = req.headers.get("user-agent").cloned().unwrap_or_default();
            let body = serde_json::json!({ "ua": ua }).to_string();
            respond(socket, "200 OK", "application/json", &body);
        } else {
            respond(
                socket,
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>T2-1</title><h1>Mobile OK</h1>",
            );
        }
    });

    // Unmodified playwright.config.ts importing directly from bare `'playwright/test'`.
    env.write(
        "playwright.config.ts",
        &format!(
            "import {{ defineConfig, devices }} from 'playwright/test';\n\
             export default defineConfig({{\n\
               testDir: './tests',\n\
               workers: 1,\n\
               use: {{\n\
                 ...devices['Desktop Chrome'],\n\
                 baseURL: '{base}',\n\
                 screenshot: 'off',\n\
               }},\n\
             }});\n"
        ),
    );

    // Unmodified ESM spec importing from all 4 bare/subpath Playwright specifiers + reporter types.
    env.write(
        "tests/esm-imports.spec.ts",
        r#"import { test, expect, devices } from 'playwright/test';
import * as pw from 'playwright';
import * as pwCore from 'playwright-core';
import * as pwReporter from '@playwright/test/reporter';
import type {
  Reporter,
  FullConfig,
  FullResult,
  Suite,
  TestCase,
  TestResult,
  TestStep,
  TestError,
  Location,
} from '@playwright/test/reporter';

const sampleReporter: Reporter = {
  onBegin(_config: FullConfig, _suite: Suite) {},
  onTestEnd(_test: TestCase, _result: TestResult) {},
  onStepEnd(_test: TestCase, _result: TestResult, _step: TestStep) {},
  onError(_error: TestError) {},
  onEnd(_result: FullResult) {},
};
const sampleLocation: Location = { file: 'esm-imports.spec.ts', line: 1, column: 1 };

test('ESM zero-edit imports and Pixel 5 device preset', async ({ browser }) => {
  const actualRuntime =
    typeof (process.versions as Record<string, string | undefined>).bun === 'string'
      ? 'bun'
      : 'node';
  expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);

  expect(typeof pw.devices).toBe('object');
  expect(typeof pwCore.devices).toBe('object');
  expect(pw.chromium.name()).toBe('chromium');
  expect(pwCore.chromium.name()).toBe('chromium');
  expect(typeof pwReporter).toBe('object');
  expect(typeof sampleReporter.onBegin).toBe('function');
  expect(sampleLocation.line).toBe(1);

  const pixel5 = devices['Pixel 5'];
  expect(pixel5.defaultBrowserType).toBe('chromium');
  expect(pixel5.isMobile).toBe(true);
  expect(pixel5.hasTouch).toBe(true);

  const ctx = await browser.newContext({ ...pixel5 });
  try {
    const page = await ctx.newPage();
    await page.goto('/echo-ua');
    const echoed = JSON.parse((await page.locator('body').textContent()) ?? '{}');
    expect(echoed.ua).toContain('Pixel 5');

    await page.goto('/mobile');
    expect(page.viewportSize()).toEqual({ width: 393, height: 727 });
    const info = await page.evaluate(() => ({
      w: window.innerWidth,
      h: window.innerHeight,
      dpr: window.devicePixelRatio,
      ua: navigator.userAgent,
      touch: navigator.maxTouchPoints > 0 || 'ontouchstart' in window,
    }));
    expect(info.w).toBe(393);
    expect(info.h).toBe(727);
    expect(info.dpr).toBeCloseTo(2.75, 2);
    expect(info.ua).toContain('Pixel 5');
    expect(info.touch).toBe(true);
  } finally {
    await ctx.close();
  }

  let ffErr: any = null;
  try {
    await browser.newContext({ ...devices['Desktop Firefox'] });
  } catch (err) {
    ffErr = err;
  }
  expect(ffErr).not.toBeNull();
  expect(String(ffErr?.message ?? ffErr)).toContain('UnsupportedByEngine');
  expect(String(ffErr?.message ?? ffErr)).not.toContain('unsupported option');
});
"#,
    );

    // Unmodified CJS spec using `require(...)` for all 4 specifiers + `devices['Pixel 5']`.
    env.write(
        "tests/cjs-imports.spec.cjs",
        r#"const { test, expect, devices } = require('playwright/test');
const pw = require('playwright');
const pwCore = require('playwright-core');
const pwReporter = require('@playwright/test/reporter');

test('CJS require zero-edit imports and Pixel 5 device preset', async ({ browser }) => {
  const actualRuntime = typeof process.versions.bun === 'string' ? 'bun' : 'node';
  expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);

  expect(typeof pw.devices).toBe('object');
  expect(typeof pwCore.devices).toBe('object');
  expect(pw.chromium.name()).toBe('chromium');
  expect(pwCore.chromium.name()).toBe('chromium');
  expect(typeof pwReporter).toBe('object');

  const ctx = await browser.newContext({ ...devices['Pixel 5'] });
  try {
    const page = await ctx.newPage();
    await page.goto('/echo-ua');
    const echoed = JSON.parse((await page.locator('body').textContent()) || '{}');
    expect(echoed.ua).toContain('Pixel 5');
    expect(page.viewportSize()).toEqual({ width: 393, height: 727 });
  } finally {
    await ctx.close();
  }
});
"#,
    );

    for runtime in RUNTIMES {
        let (ok, report, text) = env.test_json_env(
            &["--workers=1"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
            ],
        );
        assert!(ok, "T2-1 zero-edit imports failed under {runtime}:\n{text}");
        assert_eq!(
            report["stats"]["passed"].as_u64(),
            Some(2),
            "expected 2 passed specs under {runtime}:\n{report:#}"
        );
        assert_eq!(
            report["stats"]["failed"].as_u64(),
            Some(0),
            "expected 0 failed specs under {runtime}:\n{report:#}"
        );
    }
}

#[test]
fn t2_2_projects_teardown_semantics_bun_and_node() {
    let env = RunnerEnv::with_shared_daemon("pr-v180-t22", "teardown");
    assert_no_playwright_in_ancestors(&env.project_dir);

    env.write(
        "tests/setup.setup.ts",
        r#"import fs from 'node:fs';
import { test, expect } from 'playwright/test';

test('setup prepares state', async () => {
  const actualRuntime =
    typeof (process.versions as Record<string, string | undefined>).bun === 'string'
      ? 'bun'
      : 'node';
  expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);
  fs.appendFileSync(process.env.ORDER_LOG!, 'setup\n');
  if (process.env.FAIL_SETUP === '1') {
    throw new Error('intentional setup failure');
  }
});
"#,
    );

    env.write(
        "tests/app.spec.ts",
        r#"import fs from 'node:fs';
import { test } from 'playwright/test';

test('app test runs after setup', async () => {
  fs.appendFileSync(process.env.ORDER_LOG!, 'app\n');
  if (process.env.FAIL_APP === '1') {
    throw new Error('intentional app failure');
  }
});
"#,
    );

    env.write(
        "tests/cleanup.teardown.ts",
        r#"import fs from 'node:fs';
import { test } from 'playwright/test';

test('cleanup tears down state', async () => {
  fs.appendFileSync(process.env.ORDER_LOG!, 'cleanup\n');
  fs.writeFileSync(process.env.CLEANUP_SENTINEL!, 'cleaned-up');
});
"#,
    );

    env.write(
        "tests/unrelated.spec.ts",
        r#"import fs from 'node:fs';
import { test } from 'playwright/test';

test('unrelated project test', async () => {
  fs.appendFileSync(process.env.ORDER_LOG!, 'unrelated\n');
});
"#,
    );

    // Declare `cleanup` FIRST in config to prove teardown NEVER runs standalone before dependents.
    let base_config = r#"import { defineConfig } from 'playwright/test';
export default defineConfig({
  testDir: './tests',
  workers: 1,
  projects: [
    { name: 'cleanup', testMatch: /cleanup\.teardown\.ts$/ },
    { name: 'app', testMatch: /app\.spec\.ts$/, dependencies: ['setup'] },
    { name: 'setup', testMatch: /setup\.setup\.ts$/, teardown: 'cleanup' },
  ],
});
"#;

    let with_unrelated_config = r#"import { defineConfig } from 'playwright/test';
export default defineConfig({
  testDir: './tests',
  workers: 1,
  projects: [
    { name: 'cleanup', testMatch: /cleanup\.teardown\.ts$/ },
    { name: 'app', testMatch: /app\.spec\.ts$/, dependencies: ['setup'] },
    { name: 'setup', testMatch: /setup\.setup\.ts$/, teardown: 'cleanup' },
    { name: 'unrelated', testMatch: /unrelated\.spec\.ts$/ },
  ],
});
"#;

    for runtime in RUNTIMES {
        // Case A: setup -> app (failing) -> cleanup in exact order; cleanup writes sentinel after app.
        env.write("playwright.config.ts", base_config);
        let order_a = env.project_dir.join(format!("order-a-{runtime}.log"));
        let sentinel_a = env.project_dir.join(format!("sentinel-a-{runtime}.txt"));
        let _ = std::fs::remove_file(&order_a);
        let _ = std::fs::remove_file(&sentinel_a);

        let (ok_a, report_a, text_a) = env.test_json_env(
            &["--workers=1"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
                ("ORDER_LOG", order_a.to_str().unwrap()),
                ("CLEANUP_SENTINEL", sentinel_a.to_str().unwrap()),
                ("FAIL_APP", "1"),
            ],
        );
        assert!(
            !ok_a,
            "Case A should exit non-zero when app fails ({runtime}):\n{text_a}"
        );
        assert_eq!(find_project_result(&report_a, "setup")["status"], "passed", "{report_a:#}");
        assert_eq!(find_project_result(&report_a, "app")["status"], "failed", "{report_a:#}");
        assert_eq!(find_project_result(&report_a, "cleanup")["status"], "passed", "{report_a:#}");
        assert_eq!(
            read_nonempty_lines(&order_a),
            vec!["setup", "app", "cleanup"],
            "Case A order mismatch under {runtime}"
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel_a).unwrap_or_default(),
            "cleaned-up",
            "Case A cleanup sentinel missing under {runtime}"
        );

        // Case B: setup (failing) -> app skipped -> cleanup STILL runs and writes sentinel.
        let order_b = env.project_dir.join(format!("order-b-{runtime}.log"));
        let sentinel_b = env.project_dir.join(format!("sentinel-b-{runtime}.txt"));
        let _ = std::fs::remove_file(&order_b);
        let _ = std::fs::remove_file(&sentinel_b);

        let (ok_b, report_b, text_b) = env.test_json_env(
            &["--workers=1"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
                ("ORDER_LOG", order_b.to_str().unwrap()),
                ("CLEANUP_SENTINEL", sentinel_b.to_str().unwrap()),
                ("FAIL_SETUP", "1"),
            ],
        );
        assert!(
            !ok_b,
            "Case B should exit non-zero when setup fails ({runtime}):\n{text_b}"
        );
        assert_eq!(find_project_result(&report_b, "setup")["status"], "failed", "{report_b:#}");
        assert_eq!(find_project_result(&report_b, "app")["status"], "skipped", "{report_b:#}");
        assert_eq!(find_project_result(&report_b, "cleanup")["status"], "passed", "{report_b:#}");
        assert_eq!(
            read_nonempty_lines(&order_b),
            vec!["setup", "cleanup"],
            "Case B order mismatch under {runtime}: app must be skipped and cleanup must still run"
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel_b).unwrap_or_default(),
            "cleaned-up",
            "Case B cleanup sentinel missing under {runtime} when setup failed"
        );

        // Case C: `--project=app` pulls in BOTH `setup` and `cleanup`, excluding `unrelated`.
        env.write("playwright.config.ts", with_unrelated_config);
        let order_c = env.project_dir.join(format!("order-c-{runtime}.log"));
        let sentinel_c = env.project_dir.join(format!("sentinel-c-{runtime}.txt"));
        let _ = std::fs::remove_file(&order_c);
        let _ = std::fs::remove_file(&sentinel_c);

        let (ok_c, report_c, text_c) = env.test_json_env(
            &["--workers=1", "--project=app"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
                ("ORDER_LOG", order_c.to_str().unwrap()),
                ("CLEANUP_SENTINEL", sentinel_c.to_str().unwrap()),
            ],
        );
        assert!(
            ok_c,
            "Case C `--project=app` failed under {runtime}:\n{text_c}"
        );
        assert_eq!(find_project_result(&report_c, "setup")["status"], "passed", "{report_c:#}");
        assert_eq!(find_project_result(&report_c, "app")["status"], "passed", "{report_c:#}");
        assert_eq!(find_project_result(&report_c, "cleanup")["status"], "passed", "{report_c:#}");
        let tests_c = report_c["tests"].as_array().expect("tests array");
        assert_eq!(tests_c.len(), 3, "unrelated project must not run under --project=app: {report_c:#}");
        assert!(
            tests_c.iter().all(|t| t["projectName"] != "unrelated"),
            "unrelated project unexpectedly ran under {runtime}: {report_c:#}"
        );
        assert_eq!(
            read_nonempty_lines(&order_c),
            vec!["setup", "app", "cleanup"],
            "Case C order mismatch under {runtime}"
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel_c).unwrap_or_default(),
            "cleaned-up",
            "Case C cleanup sentinel missing under {runtime}"
        );
    }
}

#[test]
fn t2_2_per_project_overrides_array_global_hooks_and_tag_grep_bun_and_node() {
    let env = RunnerEnv::with_shared_daemon("pr-v180-t22", "overrides");
    assert_no_playwright_in_ancestors(&env.project_dir);

    // Array globalSetup / globalTeardown hooks.
    env.write(
        "g1.mjs",
        r#"import fs from 'node:fs';
export default async function () {
  fs.appendFileSync(process.env.HOOK_LOG, 'g1\n');
  return async () => {
    fs.appendFileSync(process.env.HOOK_LOG, 'ret1\n');
  };
}
"#,
    );
    env.write(
        "g2.mjs",
        r#"import fs from 'node:fs';
export default async function () {
  fs.appendFileSync(process.env.HOOK_LOG, 'g2\n');
  return async () => {
    fs.appendFileSync(process.env.HOOK_LOG, 'ret2\n');
  };
}
"#,
    );
    env.write(
        "t1.mjs",
        r#"import fs from 'node:fs';
export default async function () {
  fs.appendFileSync(process.env.HOOK_LOG, 't1\n');
}
"#,
    );
    env.write(
        "t2.mjs",
        r#"import fs from 'node:fs';
export default async function () {
  fs.appendFileSync(process.env.HOOK_LOG, 't2\n');
}
"#,
    );

    // Spec in top-level `testDir`: must NOT run when projects override `testDir`.
    env.write(
        "default-tests/ignored.spec.ts",
        r#"import { test } from 'playwright/test';
test('must not run when every project overrides testDir', () => {
  throw new Error('top-level testDir should have been overridden');
});
"#,
    );

    // Project alpha: `retries: 2`, `timeout: 2222`, `testDir: './suite-alpha'`, `outputDir: './out-alpha'`.
    env.write(
        "suite-alpha/alpha.spec.ts",
        r#"import fs from 'node:fs';
import { test, expect } from 'playwright/test';

test('alpha honors retries timeout testDir and outputDir', async ({}, testInfo) => {
  const actualRuntime =
    typeof (process.versions as Record<string, string | undefined>).bun === 'string'
      ? 'bun'
      : 'node';
  expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);
  expect(testInfo.timeout).toBe(2222);
  expect(testInfo.outputDir).toContain('out-alpha');
  const marker = testInfo.outputPath('alpha-marker.txt');
  fs.writeFileSync(marker, `attempt-${testInfo.retry}`);
  if (testInfo.retry < 2) {
    throw new Error(`retry needed on attempt ${testInfo.retry}`);
  }
});
"#,
    );

    // Project beta: `retries: 0`, `timeout: 3333`, `testDir: './suite-beta'`, `outputDir: './out-beta'`.
    env.write(
        "suite-beta/beta.spec.ts",
        r#"import fs from 'node:fs';
import { test, expect } from 'playwright/test';

test('beta honors timeout testDir and outputDir', async ({}, testInfo) => {
  expect(testInfo.timeout).toBe(3333);
  expect(testInfo.retry).toBe(0);
  expect(testInfo.outputDir).toContain('out-beta');
  const marker = testInfo.outputPath('beta-marker.txt');
  fs.writeFileSync(marker, 'beta-ok');
  if (process.env.HOOK_LOG) {
    fs.appendFileSync(process.env.HOOK_LOG, 'beta-test\n');
  }
});
"#,
    );

    // Short-timeout spec to verify per-project `timeout` actually aborts slow tests.
    env.write(
        "suite-short/timeout.spec.ts",
        r#"import { test } from 'playwright/test';
test('exceeds per-project timeout', async () => {
  await new Promise((resolve) => setTimeout(resolve, 2500));
});
"#,
    );

    // Tag-grep spec: ZERO `@` characters in either test title.
    env.write(
        "suite-tags/tags.spec.ts",
        r#"import { test, expect } from 'playwright/test';

test('plain login', { tag: '@smoke' }, async () => {
  const actualRuntime =
    typeof (process.versions as Record<string, string | undefined>).bun === 'string'
      ? 'bun'
      : 'node';
  expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);
  expect(1 + 1).toBe(2);
});

test('plain checkout', { tag: ['@regression', '@slow'] }, async () => {
  expect(2 + 2).toBe(4);
});
"#,
    );

    let overrides_and_hooks_config = r#"import { defineConfig } from 'playwright/test';
export default defineConfig({
  testDir: './default-tests',
  outputDir: './top-output',
  retries: 0,
  timeout: 30000,
  workers: 1,
  globalSetup: ['./g1.mjs', './g2.mjs'],
  globalTeardown: ['./t1.mjs', './t2.mjs'],
  projects: [
    {
      name: 'proj-alpha',
      testDir: './suite-alpha',
      outputDir: './out-alpha',
      retries: 2,
      timeout: 2222,
    },
    {
      name: 'proj-beta',
      testDir: './suite-beta',
      outputDir: './out-beta',
      retries: 0,
      timeout: 3333,
    },
  ],
});
"#;

    let short_timeout_config = r#"import { defineConfig } from 'playwright/test';
export default defineConfig({
  testDir: './default-tests',
  retries: 0,
  timeout: 30000,
  workers: 1,
  projects: [
    {
      name: 'proj-short',
      testDir: './suite-short',
      retries: 0,
      timeout: 350,
    },
  ],
});
"#;

    let tags_config = r#"import { defineConfig } from 'playwright/test';
export default defineConfig({
  testDir: './suite-tags',
  workers: 1,
});
"#;

    for runtime in RUNTIMES {
        // 1. Per-project overrides (`retries`, `timeout`, `testDir`, `outputDir`) + array global hooks.
        env.write("playwright.config.ts", overrides_and_hooks_config);
        let hook_log = env.project_dir.join(format!("hooks-{runtime}.log"));
        let _ = std::fs::remove_file(&hook_log);
        let _ = std::fs::remove_dir_all(env.project_dir.join("out-alpha"));
        let _ = std::fs::remove_dir_all(env.project_dir.join("out-beta"));
        let _ = std::fs::remove_dir_all(env.project_dir.join("top-output"));

        let (ok, report, text) = env.test_json_env(
            &["--workers=1"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
                ("HOOK_LOG", hook_log.to_str().unwrap()),
            ],
        );
        assert!(
            ok,
            "per-project overrides + array global hooks failed under {runtime}:\n{text}"
        );
        let tests = report["tests"].as_array().expect("tests array");
        assert_eq!(
            tests.len(),
            2,
            "expected only proj-alpha and proj-beta tests (not default-tests/ignored.spec.ts) under {runtime}: {report:#}"
        );

        let alpha = find_project_result(&report, "proj-alpha");
        assert_eq!(alpha["status"], "passed", "{alpha:#}");
        assert_eq!(alpha["retry"].as_u64(), Some(2), "proj-alpha must pass on retry 2: {alpha:#}");

        let beta = find_project_result(&report, "proj-beta");
        assert_eq!(beta["status"], "passed", "{beta:#}");
        assert_eq!(beta["retry"].as_u64().unwrap_or(0), 0, "{beta:#}");

        assert!(
            find_file_recursively(&env.project_dir.join("out-alpha"), "alpha-marker.txt"),
            "expected alpha-marker.txt inside ./out-alpha under {runtime}"
        );
        assert!(
            find_file_recursively(&env.project_dir.join("out-beta"), "beta-marker.txt"),
            "expected beta-marker.txt inside ./out-beta under {runtime}"
        );
        assert!(
            !find_file_recursively(&env.project_dir.join("top-output"), "alpha-marker.txt")
                && !find_file_recursively(&env.project_dir.join("top-output"), "beta-marker.txt"),
            "project artifacts must not spill into top-level ./top-output under {runtime}"
        );

        assert_eq!(
            read_nonempty_lines(&hook_log),
            vec!["g1", "g2", "beta-test", "ret2", "ret1", "t1", "t2"],
            "array globalSetup/globalTeardown + reverse returned teardown order mismatch under {runtime}"
        );

        // 2. Per-project `timeout` actually enforces the shorter deadline.
        env.write("playwright.config.ts", short_timeout_config);
        let (ok_to, report_to, text_to) = env.test_json_env(
            &["--workers=1"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
            ],
        );
        assert!(
            !ok_to,
            "proj-short should fail on 350ms timeout under {runtime}:\n{text_to}"
        );
        let short = find_project_result(&report_to, "proj-short");
        assert_eq!(short["status"], "failed", "{short:#}");
        assert!(
            short["errorMessage"]
                .as_str()
                .unwrap_or("")
                .contains("Test timeout of 350ms exceeded"),
            "expected 350ms timeout message under {runtime}, got: {short:#}"
        );

        // 3. Tag-only `{ tag: '@smoke' }` matched by `--grep @smoke` and excluded by `--grep-invert @smoke`.
        env.write("playwright.config.ts", tags_config);
        let (ok_grep, report_grep, text_grep) = env.test_json_env(
            &["--workers=1", "--grep", "@smoke"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
            ],
        );
        assert!(ok_grep, "--grep @smoke failed under {runtime}:\n{text_grep}");
        let grep_titles: Vec<&str> = report_grep["tests"]
            .as_array()
            .expect("tests array")
            .iter()
            .map(|t| t["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            grep_titles,
            vec!["plain login"],
            "--grep @smoke must match plain login by tag metadata under {runtime}: {report_grep:#}"
        );

        let (ok_inv, report_inv, text_inv) = env.test_json_env(
            &["--workers=1", "--grep-invert", "@smoke"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
            ],
        );
        assert!(
            ok_inv,
            "--grep-invert @smoke failed under {runtime}:\n{text_inv}"
        );
        let inv_titles: Vec<&str> = report_inv["tests"]
            .as_array()
            .expect("tests array")
            .iter()
            .map(|t| t["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            inv_titles,
            vec!["plain checkout"],
            "--grep-invert @smoke must exclude plain login under {runtime}: {report_inv:#}"
        );
    }
}
