//! `playright test --shard=x/y` and the `shard` config option (issue #61), with Playwright's
//! semantics: 1-based `current/total` validation, deterministic balanced distribution across
//! shards, CLI overriding config, exit 0 on empty shards, `--list` support, and project
//! dependencies running whole on every shard that has dependent tests.
//!
//! None of these specs opens a page. Run with `--test-threads=1`, as CI does.

use std::collections::BTreeSet;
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
        let base = std::env::temp_dir().join(format!("pr-shard-{name}-{}-{id}", std::process::id()));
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

    fn test_json(&self, args: &[&str]) -> (bool, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let text = Self::text(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?} (exit {:?}):\n{text}", out.status.code())
        });
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{text}"));
        (out.status.success(), report, text)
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

fn spec(title: &str) -> String {
    format!(
        "import {{ test, expect }} from '@crewkit/playright';\ntest('{title}', async () => {{ expect(1).toBe(1); }});\n"
    )
}

fn titles(report: &Value) -> Vec<String> {
    let mut out: Vec<String> = report["tests"]
        .as_array()
        .expect("report has tests")
        .iter()
        .map(|t| {
            assert_eq!(t["status"], "passed", "{t:#}");
            t["title"].as_str().unwrap().to_string()
        })
        .collect();
    out.sort();
    out
}

fn project_titles(report: &Value) -> Vec<String> {
    let mut out: Vec<String> = report["tests"]
        .as_array()
        .expect("report has tests")
        .iter()
        .map(|t| {
            assert_eq!(t["status"], "passed", "{t:#}");
            format!("[{}] {}", t["projectName"].as_str().unwrap(), t["title"].as_str().unwrap())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn test_shard_partitions_suite_deterministically_and_handles_empty_shards() {
    let env = RunnerEnv::new("partition");
    for name in ["a", "b", "c", "d", "e"] {
        env.write(&format!("tests/{name}.spec.ts"), &spec(&format!("test {name}")));
    }

    // 5 files across 3 shards -> 2, 2, 1; disjoint and covering all 5.
    let mut all_seen = BTreeSet::new();
    let mut counts = Vec::new();
    for shard in ["1/3", "2/3", "3/3"] {
        let (ok, report, text) = env.test_json(&["--shard", shard]);
        assert!(ok, "shard {shard} failed:\n{text}");
        let got = titles(&report);
        counts.push(got.len());
        for t in got {
            assert!(all_seen.insert(t.clone()), "duplicate test '{t}' across shards");
        }
    }
    assert_eq!(counts, vec![2, 2, 1]);
    let expected: BTreeSet<String> = ["test a", "test b", "test c", "test d", "test e"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(all_seen, expected);

    // Deterministic: re-running shard 1/3 yields the exact same subset.
    let (ok1, r1, _) = env.test_json(&["--shard=1/3"]);
    let (ok2, r2, _) = env.test_json(&["--shard=1/3"]);
    assert!(ok1 && ok2);
    assert_eq!(titles(&r1), titles(&r2));

    // `--list --shard=x/y` matches the exact same partition.
    let mut listed = BTreeSet::new();
    for shard in ["1/3", "2/3", "3/3"] {
        let out = env.run(&["test", "--list", "--json", "--shard", shard]);
        assert!(out.status.success(), "{}", RunnerEnv::text(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        for t in v["tests"].as_array().unwrap() {
            assert!(listed.insert(t["title"].as_str().unwrap().to_string()));
        }
    }
    assert_eq!(listed, expected);

    // Empty shard (6/6 on 5 files): exits 0 with an empty JSON report.
    let (ok, report, text) = env.test_json(&["--shard=6/6"]);
    assert!(ok, "empty shard must exit 0:\n{text}");
    assert_eq!(report["stats"]["passed"], 0, "{report:#}");
    assert_eq!(report["stats"]["failed"], 0, "{report:#}");
    assert!(titles(&report).is_empty(), "{report:#}");

    // Empty shard under `--list`: exits 0 with 0 tests.
    let out = env.run(&["test", "--list", "--shard=6/6"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Total: 0 tests in 0 files"),
        "{}",
        RunnerEnv::text(&out)
    );
}

#[test]
fn test_shard_validation_rejects_invalid_values() {
    let env = RunnerEnv::new("invalid");
    env.write("tests/a.spec.ts", &spec("test a"));

    for bad in ["0/3", "4/3", "1/0", "0/0", "-1/2", "abc", "1/2/3"] {
        let flag = format!("--shard={bad}");
        let out = env.run(&["test", &flag]);
        assert!(
            !out.status.success(),
            "expected {flag} to fail, got:\n{}",
            RunnerEnv::text(&out)
        );
        let text = RunnerEnv::text(&out);
        assert!(text.contains("invalid"), "expected clear error for {flag}: {text}");
    }
}

#[test]
fn test_shard_config_option_and_cli_override() {
    let env = RunnerEnv::new("config");
    env.write("tests/a.spec.ts", &spec("test a"));
    env.write("tests/b.spec.ts", &spec("test b"));
    env.write("tests/c.spec.ts", &spec("test c"));
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  shard: { current: 2, total: 3 },
});
"#,
    );

    // Config `shard` selects shard 2/3 (`test b`).
    let (ok, report, text) = env.test_json(&[]);
    assert!(ok, "{text}");
    assert_eq!(titles(&report), vec!["test b"]);

    // CLI `--shard` overrides config `shard`.
    let (ok, report, text) = env.test_json(&["--shard=1/3"]);
    assert!(ok, "{text}");
    assert_eq!(titles(&report), vec!["test a"]);

    // `shard: null` disables sharding.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  shard: null,
});
"#,
    );
    let (ok, report, text) = env.test_json(&[]);
    assert!(ok, "{text}");
    assert_eq!(titles(&report), vec!["test a", "test b", "test c"]);

    // Invalid config `shard` fails cleanly.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  shard: { current: 0, total: 2 },
});
"#,
    );
    let out = env.run(&["test"]);
    assert!(!out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(
        RunnerEnv::text(&out).contains("invalid shard"),
        "{}",
        RunnerEnv::text(&out)
    );
}

#[test]
fn test_shard_with_projects_and_dependencies() {
    let env = RunnerEnv::new("deps");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './specs',
  workers: 1,
  projects: [
    { name: 'setup', testMatch: /setup\.spec\.ts$/ },
    { name: 'app', testMatch: /app-.*\.spec\.ts$/, dependencies: ['setup'] },
  ],
});
"#,
    );
    env.write("specs/setup.spec.ts", &spec("prepare"));
    env.write("specs/app-1.spec.ts", &spec("first"));
    env.write("specs/app-2.spec.ts", &spec("second"));

    // Shard 1/2: setup runs whole + app-1.
    let (ok, r1, text1) = env.test_json(&["--shard=1/2"]);
    assert!(ok, "{text1}");
    assert_eq!(project_titles(&r1), vec!["[app] first", "[setup] prepare"]);

    // Shard 2/2: setup runs whole + app-2.
    let (ok, r2, text2) = env.test_json(&["--shard=2/2"]);
    assert!(ok, "{text2}");
    assert_eq!(project_titles(&r2), vec!["[app] second", "[setup] prepare"]);

    // Shard 3/3 (empty shard): neither app nor setup runs, exits 0.
    let (ok, r3, text3) = env.test_json(&["--shard=3/3"]);
    assert!(ok, "empty shard with deps must exit 0:\n{text3}");
    assert!(project_titles(&r3).is_empty(), "{r3:#}");
}

#[test]
fn test_shard_across_independent_projects_without_spurious_warnings() {
    let env = RunnerEnv::new("multi-project");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './specs',
  workers: 1,
  projects: [
    { name: 'alpha', testMatch: /alpha\.spec\.ts$/ },
    { name: 'beta', testMatch: /beta\.spec\.ts$/ },
  ],
});
"#,
    );
    env.write("specs/alpha.spec.ts", &spec("a1"));
    env.write("specs/beta.spec.ts", &spec("b1"));

    let (ok1, r1, text1) = env.test_json(&["--shard=1/2"]);
    assert!(ok1, "{text1}");
    assert_eq!(project_titles(&r1), vec!["[alpha] a1"]);
    assert!(!text1.contains("matched no test files"), "unexpected warning:\n{text1}");

    let (ok2, r2, text2) = env.test_json(&["--shard=2/2"]);
    assert!(ok2, "{text2}");
    assert_eq!(project_titles(&r2), vec!["[beta] b1"]);
    assert!(!text2.contains("matched no test files"), "unexpected warning:\n{text2}");
}
