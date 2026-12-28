//! A test worker that exits early (an unhandled rejection, a spec that throws on import) must not
//! make tests vanish from the summary and the reports (issue #5). As in Playwright, the test the
//! worker was running fails with the worker's error and the tests it had not run go to a new
//! worker.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use serde_json::Value;

use crate::common::{find_test as find, RunnerEnv};

fn new_env(name: &str) -> RunnerEnv {
    RunnerEnv::with_shared_single_engine("pr-crash", name, "chromium", None)
}

fn assert_stats(report: &Value, passed: u64, failed: u64, skipped: u64) {
    let stats = &report["stats"];
    assert_eq!(
        (stats["passed"].as_u64(), stats["failed"].as_u64(), stats["skipped"].as_u64()),
        (Some(passed), Some(failed), Some(skipped)),
        "{report:#}"
    );
    assert_eq!(
        report["tests"].as_array().map(|a| a.len() as u64),
        Some(passed + failed + skipped),
        "{report:#}"
    );
}

const CRASHING_SPEC: &str = r#"import { expect, test } from '@crewkit/playright';

test('a1 passes', async () => {
  expect(1).toBe(1);
});

test('a2 leaves an unhandled rejection behind', async ({ page }) => {
  void Promise.reject(new Error('unhandled in a2'));
  await page.waitForTimeout(200);
});

test('a3 passes', async () => {
  expect(3).toBe(3);
});
"#;

const OTHER_SPEC: &str = r#"import { expect, test } from '@crewkit/playright';

test('b1 passes', async () => {
  expect(1).toBe(1);
});

test('b2 fails', async () => {
  expect(2).toBe(3);
});
"#;

/// The issue's reproduction: the test running when the worker died fails with the worker's
/// error; the rest of its file and the other file run on a new worker.
#[test]
fn crashed_worker_fails_its_test_and_the_rest_still_run() {
    let env = new_env("midtest");
    env.write("tests/a.spec.ts", CRASHING_SPEC);
    env.write("tests/b.spec.ts", OTHER_SPEC);
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 3, 2, 0);
    for title in ["a1 passes", "a3 passes", "b1 passes"] {
        assert_eq!(find(&report, title)["status"], "passed", "{title}: {report:#}");
    }
    let crashed = find(&report, "a2 leaves an unhandled rejection behind");
    assert_eq!(crashed["status"], "failed", "{report:#}");
    let msg = crashed["errorMessage"].as_str().unwrap_or_default();
    assert!(msg.contains("unhandled in a2"), "{msg}");
    assert_eq!(find(&report, "b2 fails")["status"], "failed", "{report:#}");
}

/// A spec that throws on import fails on its own; the other files still run.
#[test]
fn spec_that_fails_to_load_is_reported_and_the_rest_still_run() {
    let env = new_env("load");
    env.write("tests/a.spec.ts", "throw new Error('broken on import');\n");
    env.write("tests/b.spec.ts", OTHER_SPEC);
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 1, 2, 0);
    let broken = find(&report, "tests/a.spec.ts: failed to load");
    assert_eq!(broken["status"], "failed", "{report:#}");
    let msg = broken["errorMessage"].as_str().unwrap_or_default();
    assert!(msg.contains("broken on import"), "{msg}");
    assert_eq!(find(&report, "b1 passes")["status"], "passed", "{report:#}");
    assert_eq!(find(&report, "b2 fails")["status"], "failed", "{report:#}");
}

/// A worker that dies while loading a file, before any test: that file is reported as not run
/// (rerunning it would kill the next worker the same way) and the other files still run.
#[test]
fn worker_dying_while_loading_a_file_reports_that_file_as_not_run() {
    let env = new_env("noprogress");
    env.write("tests/a.spec.ts", "process.exit(2);\n");
    env.write("tests/b.spec.ts", OTHER_SPEC);
    env.write("tests/c.spec.ts", "import { test } from '@crewkit/playright';\ntest('c1 passes', async () => {});\n");
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 2, 2, 0);
    let r = find(&report, "tests/a.spec.ts: not run: the test worker exited");
    assert_eq!(r["status"], "failed", "{report:#}");
    let msg = r["errorMessage"].as_str().unwrap_or_default();
    assert!(msg.contains("exit status: 2"), "{msg}");
    assert_eq!(find(&report, "b1 passes")["status"], "passed", "{report:#}");
    assert_eq!(find(&report, "b2 fails")["status"], "failed", "{report:#}");
    assert_eq!(find(&report, "c1 passes")["status"], "passed", "{report:#}");
}

/// A crash while loading a later file blames that file, not the ones loaded before it.
#[test]
fn crash_while_loading_a_later_file_blames_that_file() {
    let env = new_env("laterload");
    env.write("tests/a.spec.ts", OTHER_SPEC);
    env.write("tests/b.spec.ts", "process.exit(2);\n");
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 1, 2, 0);
    find(&report, "tests/b.spec.ts: not run: the test worker exited");
    assert_eq!(find(&report, "b1 passes")["status"], "passed", "{report:#}");
}

#[test]
fn zero_exit_during_after_all_fails_last_test_and_preserves_other_files() {
    let env = new_env("afterallzero");
    env.write(
        "tests/a.spec.ts",
        r#"import { test } from '@crewkit/playright';
test('first', () => {});
test('last', () => {});
test.afterAll(() => process.exit(0));
"#,
    );
    env.write("tests/b.spec.ts", "import { test } from '@crewkit/playright'; test('other', () => {});");
    let (code, report, text) = env.test_json_code(&["--workers=1"]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 2, 1, 0);
    assert_eq!(find(&report, "first")["status"], "passed");
    assert_eq!(find(&report, "other")["status"], "passed");
    let last = find(&report, "last");
    assert_eq!(last["status"], "failed");
    assert!(last["errorMessage"].as_str().unwrap().contains("worker process exited unexpectedly"));

    let out = env.run(&["test", "--reporter=list"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.lines().any(|line| line.contains('✘') && line.contains("› last")), "{stdout}");
    assert!(!stdout.lines().any(|line| line.contains('✓') && line.contains("› last")), "{stdout}");

    let out = env.run(&["test", "--reporter=line", "tests/a.spec.ts"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[2/2] tests/a.spec.ts:3:5 › last"), "{stdout}");
}

#[test]
fn zero_exit_during_test_is_a_failure() {
    let env = new_env("bodyzero");
    env.write("tests/a.spec.ts", "import { test } from '@crewkit/playright'; test('early', () => process.exit(0));");
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 0, 1, 0);
    assert_eq!(find(&report, "early")["status"], "failed");
}
