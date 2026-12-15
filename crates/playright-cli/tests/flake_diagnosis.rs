//! Integration tests for issue #130: Flake diagnosis for agents in failure capsules.
//!
//! None of these specs opens a browser page. Run with `--test-threads=1`, as CI does.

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
        let base = std::env::temp_dir().join(format!("pr-fdiag-{name}-{}-{id}", std::process::id()));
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
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn write_sample_suite(env: &RunnerEnv) {
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n  testDir: './e2e',\n  workers: 1,\n  retries: 1,\n});\n",
    );
    env.write(
        "e2e/diagnosis.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('clean pass has no diagnosis', async () => {
  expect(1 + 1).toBe(2);
});

test('flaky pass gets retry diagnosis', async ({}, testInfo) => {
  expect(testInfo.retry).toBe(1);
});

test('assertion mismatch gets assertion-race diagnosis', async () => {
  expect('Loading...').toBe('Ready');
});

test('timeout failure gets timeout-race diagnosis', async () => {
  throw new Error('Test timeout of 5000ms exceeded.');
});
"#,
    );
}

#[test]
fn test_flake_diagnosis_in_json_agent_list_and_html_reporters() {
    let env = RunnerEnv::new("all");
    write_sample_suite(&env);

    // 1. JSON reporter includes structured `diagnosis` on failed and flaky tests, omits on clean passes.
    let out = env.run(&["test", "--reporter=json"]);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let start = stdout.find("{\n  \"stats\"").expect("JSON report on stdout");
    let report: Value = serde_json::from_str(&stdout[start..]).expect("valid JSON report");
    let tests = report["tests"].as_array().expect("tests array");
    assert_eq!(tests.len(), 4);

    let find_test = |title: &str| -> &Value {
        tests
            .iter()
            .find(|t| t["title"].as_str() == Some(title))
            .unwrap_or_else(|| panic!("missing test {title} in {tests:?}"))
    };

    let clean = find_test("clean pass has no diagnosis");
    assert!(clean.get("diagnosis").is_none(), "clean pass must not have diagnosis: {clean}");

    let flaky = find_test("flaky pass gets retry diagnosis");
    let flaky_diag = flaky.get("diagnosis").expect("flaky pass should have diagnosis");
    assert!(
        flaky_diag["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap_or("").contains("Passed on retry 1")),
        "missing retry evidence: {flaky_diag}"
    );

    let assertion = find_test("assertion mismatch gets assertion-race diagnosis");
    let assertion_diag = assertion.get("diagnosis").expect("assertion failure should have diagnosis");
    assert_eq!(assertion_diag["category"], "assertion-race");
    assert!(assertion_diag["confidence"].as_f64().unwrap_or(0.0) > 0.5);
    assert!(!assertion_diag["summary"].as_str().unwrap_or("").is_empty());
    assert!(!assertion_diag["suggestion"].as_str().unwrap_or("").is_empty());

    let timeout = find_test("timeout failure gets timeout-race diagnosis");
    let timeout_diag = timeout.get("diagnosis").expect("timeout failure should have diagnosis");
    assert_eq!(timeout_diag["category"], "timeout-race");
    assert!(timeout_diag["confidence"].as_f64().unwrap_or(0.0) > 0.5);

    // 2. Agent reporter prints structured diagnosis lines and suggestions.
    let out = env.run(&["test", "--reporter=agent"]);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    let agent_out = String::from_utf8_lossy(&out.stdout);
    assert!(
        agent_out.contains("Diagnosis [assertion-race,"),
        "missing assertion-race diagnosis in agent output:\n{agent_out}"
    );
    assert!(
        agent_out.contains("Diagnosis [timeout-race,"),
        "missing timeout-race diagnosis in agent output:\n{agent_out}"
    );
    assert!(
        agent_out.contains("Suggestion:"),
        "missing suggestion in agent output:\n{agent_out}"
    );

    // 3. List reporter prints compact diagnosis lines in failure summary.
    let out = env.run(&["test", "--reporter=list"]);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    let list_out = String::from_utf8_lossy(&out.stdout);
    assert!(
        list_out.contains("Diagnosis [assertion-race,"),
        "missing assertion-race diagnosis in list output:\n{list_out}"
    );
    assert!(
        list_out.contains("Diagnosis [timeout-race,"),
        "missing timeout-race diagnosis in list output:\n{list_out}"
    );

    // 4. HTML reporter embeds diagnosis data and renders safe Flake Diagnosis card.
    let out = env.run(&["test", "--reporter=html"]);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    let html_path = env.project_dir.join("playwright-report/index.html");
    assert!(html_path.exists(), "missing HTML report at {}", html_path.display());
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("\"assertion-race\""), "missing assertion-race in HTML payload");
    assert!(html.contains("\"timeout-race\""), "missing timeout-race in HTML payload");
    assert!(html.contains("Flake Diagnosis"), "missing Flake Diagnosis card UI in HTML");
}
