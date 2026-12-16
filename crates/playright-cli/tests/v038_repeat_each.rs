//! `playright test --repeat-each <N>` and the `repeatEach` config option (issue #25), with
//! Playwright's semantics: each selected test runs N times in one run, each repetition is its
//! own result (`testInfo.repeatEachIndex`, its own `outputDir`), the repetitions spread across
//! workers, and the CLI value replaces the config's for the projects the run is about but not
//! for the projects they depend on.
//!
//! None of these specs opens a page. Run with `--test-threads=1`, as CI does.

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
        let base = std::env::temp_dir().join(format!("pr-v038-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        Self { runtime_dir, project_dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            // The three repetitions synchronize at a barrier, even on small CI runners.
            .env("PLAYRIGHT_MAX_WORKERS", "3")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED");
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// Runs `playright test … --json`; returns the exit status and the parsed report.
    fn test_json(&self, args: &[&str]) -> (bool, Value) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?}:\n{}", Self::text(&out))
        });
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{}", Self::text(&out)));
        (out.status.success(), report)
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

fn tests(report: &Value) -> &Vec<Value> {
    report["tests"].as_array().expect("report has a tests array")
}

/// `repeatEachIndex` of a result; absent means 0, as in Playwright's reports.
fn repeat_index(r: &Value) -> u64 {
    r.get("repeatEachIndex").and_then(Value::as_u64).unwrap_or(0)
}

/// How many results each project reported, as `name=count` sorted by name.
fn per_project(report: &Value) -> String {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for r in tests(report) {
        *counts.entry(r["projectName"].as_str().unwrap_or("").to_string()).or_default() += 1;
    }
    counts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
}

/// A test that fails on its second repetition only: the flag reports each repetition on its
/// own, gives each its index and output directory, and runs them side by side.
#[test]
fn test_repeat_each_reports_every_repetition_and_spreads_them_across_workers() {
    let env = RunnerEnv::new("cli");
    // Each repetition leaves a marker, then waits until all three exist: that only happens
    // when the three run at the same time, in three workers.
    env.write(
        "tests/flaky.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import fs from 'node:fs';
import path from 'node:path';
const dir = path.join(process.cwd(), 'markers');
test('sometimes fails', async ({}, testInfo) => {
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(
    path.join(dir, String(testInfo.repeatEachIndex)),
    JSON.stringify({ parallelIndex: testInfo.parallelIndex, outputDir: testInfo.outputDir })
  );
  // Generous: the tests run niced on a machine in use.
  const deadline = Date.now() + 25_000;
  while (fs.readdirSync(dir).length < 3) {
    if (Date.now() > deadline) throw new Error('the repetitions did not run in parallel');
    await new Promise((r) => setTimeout(r, 25));
  }
  expect(testInfo.repeatEachIndex).not.toBe(1);
});
"#,
    );

    let (ok, report) = env.test_json(&["--repeat-each", "3", "--workers", "3"]);
    assert!(!ok, "the failing repetition must fail the run: {report:#}");
    let results = tests(&report);
    assert_eq!(results.len(), 3, "one result per repetition: {report:#}");
    let mut indexes: Vec<u64> = results.iter().map(repeat_index).collect();
    indexes.sort_unstable();
    assert_eq!(indexes, vec![0, 1, 2], "{report:#}");
    for r in results {
        assert_eq!(r["title"], "sometimes fails", "{r:#}");
        let expected = if repeat_index(r) == 1 { "failed" } else { "passed" };
        assert_eq!(r["status"], expected, "{r:#}");
        if repeat_index(r) == 0 {
            assert!(r.get("repeatEachIndex").is_none(), "index 0 is left out, as in Playwright: {r:#}");
        }
    }
    let failed = results.iter().find(|r| r["status"] == "failed").unwrap();
    assert!(
        !failed["errorMessage"].as_str().unwrap_or("").contains("did not run in parallel"),
        "{failed:#}"
    );
    assert_eq!(report["stats"]["passed"], 2, "{report:#}");
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");

    let marker = |i: u32| -> Value {
        let raw = std::fs::read_to_string(env.project_dir.join("markers").join(i.to_string())).unwrap();
        serde_json::from_str(&raw).unwrap()
    };
    let mut slots: Vec<u64> = (0..3).map(|i| marker(i)["parallelIndex"].as_u64().unwrap()).collect();
    slots.sort_unstable();
    assert_eq!(slots, vec![0, 1, 2], "each live worker has its own parallelIndex");
    let dirs: Vec<String> = (0..3).map(|i| marker(i)["outputDir"].as_str().unwrap().to_string()).collect();
    assert!(!dirs[0].contains("repeat"), "{dirs:?}");
    assert!(dirs[1].ends_with("-repeat1"), "{dirs:?}");
    assert!(dirs[2].ends_with("-repeat2"), "{dirs:?}");

    // With no `--workers`, the default worker count accounts for the repetitions too.
    std::fs::remove_dir_all(env.project_dir.join("markers")).unwrap();
    let (_, report) = env.test_json(&["--repeat-each", "3"]);
    let results = tests(&report);
    assert_eq!(results.len(), 3, "{report:#}");
    assert_eq!(report["stats"]["passed"], 2, "repetitions 0 and 2 run in parallel: {report:#}");

    // The terminal and JUnit reports tell the repetitions apart.
    std::fs::remove_dir_all(env.project_dir.join("markers")).unwrap();
    let out = env.run(&["test", "--repeat-each", "3", "--workers", "3", "--reporter", "list"]);
    let text = RunnerEnv::text(&out);
    assert!(text.contains("(repeat #1)") && text.contains("(repeat #2)"), "{text}");
    std::fs::remove_dir_all(env.project_dir.join("markers")).unwrap();
    env.run(&["test", "--repeat-each", "3", "--workers", "3", "--reporter", "junit"]);
    let xml = std::fs::read_to_string(env.project_dir.join("test-results/junit.xml")).unwrap();
    assert!(xml.contains("name=\"sometimes fails (repeat #1)\""), "{xml}");
}

/// `repeatEach` at the top of the config and per project, the CLI over both, and dependency
/// projects that keep their configured value whatever the CLI asks.
#[test]
fn test_repeat_each_config_precedence_and_dependency_projects() {
    let env = RunnerEnv::new("config");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  repeatEach: 2,
  projects: [
    { name: 'setup', testMatch: '**/*.setup.ts' },
    { name: 'main', testMatch: '**/main.spec.ts', dependencies: ['setup'], repeatEach: 3 },
    { name: 'other', testMatch: '**/other.spec.ts' },
  ],
});
"#,
    );
    env.write(
        "e2e/auth.setup.ts",
        "import { test as setup } from '@crewkit/playright';\nsetup('prepare', async () => {});\n",
    );
    env.write(
        "e2e/main.spec.ts",
        "import { test } from '@crewkit/playright';\ntest('main case', async () => {});\n",
    );
    env.write(
        "e2e/other.spec.ts",
        "import { test } from '@crewkit/playright';\ntest('other case', async () => {});\n",
    );

    // Project value over the top-level one, which applies to the others (dependencies too).
    let (ok, report) = env.test_json(&[]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "main=3 other=2 setup=2", "{report:#}");

    // The CLI replaces both for the projects the run is about; `setup` only runs because
    // `main` depends on it, so it keeps its configured value.
    let (ok, report) = env.test_json(&["--repeat-each", "1"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "main=1 other=1 setup=2", "{report:#}");
    let (ok, report) = env.test_json(&["--repeat-each", "4"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "main=4 other=4 setup=2", "{report:#}");

    // Selected on its own, `setup` is what the run is about.
    let (ok, report) = env.test_json(&["--repeat-each", "4", "--project", "setup"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "setup=4", "{report:#}");

    // Under `--grep`, a selected project still brings its dependency in whole, at its own count.
    let (ok, report) = env.test_json(&["--repeat-each", "4", "--grep", "main case"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "main=4 setup=2", "{report:#}");

    // Same when `--grep` selects only `setup`'s test (#24): `main` has nothing selected, so it
    // brings nothing in, and `setup` runs as a project the run is about.
    let (ok, report) = env.test_json(&["--repeat-each", "4", "--grep", "prepare"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "setup=4", "{report:#}");

    // 0, as in Playwright, runs each test once.
    let (ok, report) = env.test_json(&["--repeat-each", "0", "--project", "other"]);
    assert!(ok, "{report:#}");
    assert_eq!(per_project(&report), "other=1", "{report:#}");
}
