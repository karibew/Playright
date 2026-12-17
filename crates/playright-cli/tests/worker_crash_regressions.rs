//! A test worker that exits early (an unhandled rejection, a spec that throws on import) must not
//! make tests vanish from the summary and the reports (issue #5). As in Playwright, the test the
//! worker was running fails with the worker's error and the tests it had not run go to a new
//! worker.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-crash-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        env.write(
            "playright.config.ts",
            "import { defineConfig } from '@crewkit/playright';\n\
             export default defineConfig({ testDir: './tests', workers: 1, use: { engine: 'chromium' } });\n",
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd.output().expect("failed to execute playright")
    }

    /// Runs `playright test <args> --json`: the exit code and the JSON report.
    fn test_json(&self, args: &[&str]) -> (Option<i32>, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let text = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
        let start = stdout
            .find("{\n  \"stats\"")
            .unwrap_or_else(|| panic!("no JSON report for {args:?}:\n{text}"));
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{text}"));
        (out.status.code(), report, text)
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn find<'a>(report: &'a Value, title: &str) -> &'a Value {
    report["tests"]
        .as_array()
        .expect("tests array")
        .iter()
        .find(|t| t["title"] == title)
        .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"))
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
    let env = RunnerEnv::new("midtest");
    env.write("tests/a.spec.ts", CRASHING_SPEC);
    env.write("tests/b.spec.ts", OTHER_SPEC);
    let (code, report, text) = env.test_json(&[]);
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
    let env = RunnerEnv::new("load");
    env.write("tests/a.spec.ts", "throw new Error('broken on import');\n");
    env.write("tests/b.spec.ts", OTHER_SPEC);
    let (code, report, text) = env.test_json(&[]);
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
    let env = RunnerEnv::new("noprogress");
    env.write("tests/a.spec.ts", "process.exit(2);\n");
    env.write("tests/b.spec.ts", OTHER_SPEC);
    env.write("tests/c.spec.ts", "import { test } from '@crewkit/playright';\ntest('c1 passes', async () => {});\n");
    let (code, report, text) = env.test_json(&[]);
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
    let env = RunnerEnv::new("laterload");
    env.write("tests/a.spec.ts", OTHER_SPEC);
    env.write("tests/b.spec.ts", "process.exit(2);\n");
    let (code, report, text) = env.test_json(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 1, 2, 0);
    find(&report, "tests/b.spec.ts: not run: the test worker exited");
    assert_eq!(find(&report, "b1 passes")["status"], "passed", "{report:#}");
}

#[test]
fn zero_exit_during_after_all_fails_last_test_and_preserves_other_files() {
    let env = RunnerEnv::new("afterallzero");
    env.write(
        "tests/a.spec.ts",
        r#"import { test } from '@crewkit/playright';
test('first', () => {});
test('last', () => {});
test.afterAll(() => process.exit(0));
"#,
    );
    env.write("tests/b.spec.ts", "import { test } from '@crewkit/playright'; test('other', () => {});");
    let (code, report, text) = env.test_json(&["--workers=1"]);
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
    let env = RunnerEnv::new("bodyzero");
    env.write("tests/a.spec.ts", "import { test } from '@crewkit/playright'; test('early', () => process.exit(0));");
    let (code, report, text) = env.test_json(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_stats(&report, 0, 1, 0);
    assert_eq!(find(&report, "early")["status"], "failed");
}
