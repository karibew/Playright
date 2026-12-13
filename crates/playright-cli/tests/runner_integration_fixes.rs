//! Runner fixes found in the review of the integration branch (#72, #63, #62).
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
        let dir = std::env::temp_dir().join(format!("pi-{name}-{}-{id}", std::process::id()));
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
        self.run_in(&self.project_dir, args)
    }

    fn run_in(&self, dir: &std::path::Path, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(dir)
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

fn config(extra: &str) -> String {
    format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{ testDir: './tests', workers: 1, {extra} use: {{ engine: 'chromium' }} }});\n"
    )
}

/// R-72-1: the worker sends `test_teardown` as soon as the body ends, and the runner allowed
/// only a fixed 15s for everything left, whatever the test timeout. An afterEach that takes
/// longer than that but stays within the test timeout is a pass, as in Playwright.
#[test]
fn slow_after_each_within_the_test_timeout_passes() {
    let env = RunnerEnv::new("afe");
    env.write("playright.config.ts", &config("timeout: 30000,"));
    env.write(
        "tests/slow.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.afterEach(async () => {
  await new Promise((r) => setTimeout(r, 16000));
});

test('body is quick, afterEach is slow', async () => {
  expect(1).toBe(1);
});
"#,
    );
    let (code, report, text) = env.test_json(&[]);
    let t = find(&report, "body is quick, afterEach is slow");
    assert_eq!(t["status"], "passed", "{text}\n{report:#}");
    assert_eq!(code, Some(0), "{text}");
}

/// R-72-2: the watchdog of a test started at `test_begin`, before the previous group's
/// afterAll and the new group's beforeAll, so two slow hooks (each within the timeout) got the
/// test killed and blamed.
#[test]
fn slow_hooks_before_the_test_do_not_trip_the_watchdog() {
    let env = RunnerEnv::new("hooks");
    env.write("playright.config.ts", &config("timeout: 3000,"));
    env.write(
        "tests/hooks.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.describe('first', () => {
  test.afterAll(async () => {
    await new Promise((r) => setTimeout(r, 2500));
  });
  test('first test', async () => {
    expect(1).toBe(1);
  });
});

test.describe('second', () => {
  test.beforeAll(async () => {
    await new Promise((r) => setTimeout(r, 2500));
  });
  test('second test', async () => {
    expect(2).toBe(2);
  });
});
"#,
    );
    let (code, report, text) = env.test_json(&[]);
    assert_eq!(find(&report, "first test")["status"], "passed", "{text}\n{report:#}");
    assert_eq!(find(&report, "second test")["status"], "passed", "{text}\n{report:#}");
    assert_eq!(code, Some(0), "{text}");
}

/// R-72-3: a test the watchdog killed (a synchronous loop) went into `exclude_tests`, so
/// `retries` never applied. It is retried in a new worker, and fails with the timeout message
/// once its retries are used up.
#[test]
fn watchdog_killed_test_is_retried_in_a_new_worker() {
    let env = RunnerEnv::new("wdr");
    env.write("playright.config.ts", &config("timeout: 1000, retries: 1,"));
    env.write(
        "tests/loop.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('hangs once', async ({}, testInfo) => {
  if (testInfo.retry === 0) {
    for (;;) {}
  }
  expect(testInfo.retry).toBe(1);
});

test('hangs every time', async () => {
  for (;;) {}
});
"#,
    );
    let (code, report, text) = env.test_json(&[]);
    let once = find(&report, "hangs once");
    assert_eq!(once["status"], "passed", "{text}\n{report:#}");
    assert_eq!(once["retry"], 1, "{report:#}");
    let always = find(&report, "hangs every time");
    assert_eq!(always["status"], "failed", "{report:#}");
    assert_eq!(always["retry"], 1, "{report:#}");
    assert_eq!(always["errorMessage"], "Test timeout of 1000ms exceeded.", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-63-1: without `projects` in the config, failures are saved under the engine name but
/// `--last-failed` looked them up under "", so it reran nothing.
#[test]
fn last_failed_without_projects_reruns_the_failure() {
    let env = RunnerEnv::new("lf");
    env.write(
        "tests/lf.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('good', async () => {
  expect(1).toBe(1);
});

test('bad', async () => {
  expect(1).toBe(2);
});
"#,
    );
    let (code, _, text) = env.test_json(&[]);
    assert_eq!(code, Some(1), "{text}");
    let (code, report, text) = env.test_json(&["--last-failed"]);
    assert_eq!(report["tests"].as_array().map(|a| a.len()), Some(1), "{text}\n{report:#}");
    assert_eq!(find(&report, "bad")["status"], "failed", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-63-2: `git ls-files --others` prints paths relative to the working directory, and they
/// were joined to the repository root, so a new untracked spec was missed from a subdirectory.
#[test]
fn only_changed_sees_untracked_specs_from_a_subdirectory() {
    let env = RunnerEnv::new("oc");
    env.write("tests/old.spec.ts", "import { test } from '@crewkit/playright';\ntest('old', async () => {});\n");
    let git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(&env.project_dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);
    env.write(
        "tests/sub/new.spec.ts",
        "import { test } from '@crewkit/playright';\ntest('brand new', async () => {});\n",
    );
    let sub = env.project_dir.join("tests/sub");
    let out = env.run_in(
        &sub,
        &["test", "--config", "../../playright.config.ts", "--only-changed", "--list", "--json"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed["total"], 1, "{listed:#}");
    assert_eq!(listed["tests"][0]["title"], "brand new", "{listed:#}");
}

/// R-62-1: a test still running when the run stops (`--global-timeout`) vanished from every
/// report and `.last-run.json` said "passed". It is reported as interrupted and the run fails.
#[test]
fn global_timeout_reports_the_running_test_as_interrupted() {
    let env = RunnerEnv::new("gt");
    env.write(
        "tests/slow.spec.ts",
        r#"import { test } from '@crewkit/playright';

test('very slow test', async () => {
  await new Promise((r) => setTimeout(r, 20000));
});
"#,
    );
    let (code, report, text) = env.test_json(&["--global-timeout", "3000"]);
    assert_eq!(code, Some(1), "{text}");
    let t = find(&report, "very slow test");
    assert_eq!(t["status"], "interrupted", "{report:#}");
    assert_eq!(report["stats"]["interrupted"], 1, "{report:#}");
    let last = std::fs::read_to_string(env.project_dir.join("test-results/.last-run.json")).unwrap();
    let last: Value = serde_json::from_str(&last).unwrap();
    assert_eq!(last["status"], "failed", "{last:#}");
}

/// R-62-1, `--max-failures`: the failure of one worker stops the others, and the test a stopped
/// worker was running is reported as interrupted instead of vanishing.
#[test]
fn max_failures_reports_the_other_workers_running_test_as_interrupted() {
    let env = RunnerEnv::new("mf");
    env.write("playright.config.ts", &config("").replace("workers: 1", "workers: 2"));
    env.write(
        "tests/a-fail.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('fails late', async () => {
  await new Promise((r) => setTimeout(r, 4000));
  expect(1).toBe(2);
});
"#,
    );
    env.write(
        "tests/b-slow.spec.ts",
        r#"import { test } from '@crewkit/playright';

test('still running', async () => {
  await new Promise((r) => setTimeout(r, 25000));
});
"#,
    );
    let (code, report, text) = env.test_json(&["-x"]);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(find(&report, "fails late")["status"], "failed", "{report:#}");
    assert_eq!(find(&report, "still running")["status"], "interrupted", "{report:#}");
}
