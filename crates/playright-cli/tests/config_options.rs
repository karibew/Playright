//! Integration tests for GitHub issue #71 config options:
//! `snapshotPathTemplate`, `preserveOutput`, `metadata`, `captureGitInfo`, and `tsconfig`.
//!
//! None of these specs opens a browser page. Run with `--test-threads=1`, as CI does.

use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(_name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("c71-{}-{id}", std::process::id()));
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
            .env_remove("CI")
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

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = self.command(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn test_json_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (bool, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run_with_env(&full, extra_env);
        let text = Self::text(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?} (exit {:?}):\n{text}", out.status.code())
        });
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{text}"));
        (out.status.success(), report, text)
    }

    fn test_json(&self, args: &[&str]) -> (bool, Value, String) {
        self.test_json_env(args, &[])
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.command(&["daemon", "stop"]).output();
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn snapshot_path_template_expands_placeholders_and_supports_project_override() {
    let env = RunnerEnv::new("snapshot-template");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  snapshotDir: './custom-snaps',
  snapshotPathTemplate: '{snapshotDir}/{testFileDir}/{testFileName}/{testName}/{arg}{-projectName}-{platform}{ext}',
  projects: [
    { name: 'Desktop Chrome' },
    {
      name: 'Mobile',
      snapshotPathTemplate: '{testDir}/mobile-snaps/{testFilePath}/{arg}{ext}',
    },
  ],
});
"#,
    );
    env.write(
        "e2e/nested/demo.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import path from 'node:path';

test.describe('Home', () => {
  test('renders card', async ({}, testInfo) => {
    const p = testInfo.snapshotPath('hero.txt');
    if (testInfo.projectName === 'Desktop Chrome') {
      expect(p).toContain(path.join('custom-snaps', 'nested', 'demo.spec.ts', 'Home-renders-card', `hero-Desktop-Chrome-${process.platform}.txt`));
    } else {
      expect(p).toContain(path.join('e2e', 'mobile-snaps', 'nested', 'demo.spec.ts', 'hero.txt'));
    }
    expect('hello snapshot').toMatchSnapshot('hero.txt');
  });
});
"#,
    );

    // First run with --update-snapshots creates the snapshots at the templated paths.
    let (ok, report, text) = env.test_json(&["--update-snapshots"]);
    assert!(ok, "update-snapshots failed:\n{text}");
    assert_eq!(report["stats"]["passed"], 2, "{report:#}");

    let node_platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let desktop_snap = env.project_dir.join(format!(
        "custom-snaps/nested/demo.spec.ts/Home-renders-card/hero-Desktop-Chrome-{node_platform}.txt",
    ));
    let mobile_snap = env
        .project_dir
        .join("e2e/mobile-snaps/nested/demo.spec.ts/hero.txt");
    assert!(desktop_snap.is_file(), "expected desktop snapshot at {}", desktop_snap.display());
    assert!(mobile_snap.is_file(), "expected mobile snapshot at {}", mobile_snap.display());

    // Second run without --update-snapshots compares against the templated snapshots and passes.
    let (ok2, report2, text2) = env.test_json(&[]);
    assert!(ok2, "second run failed:\n{text2}");
    assert_eq!(report2["stats"]["passed"], 2, "{report2:#}");
}

#[test]
fn preserve_output_always_failures_only_and_never() {
    let env = RunnerEnv::new("preserve-output");
    env.write(
        "e2e/out.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import fs from 'node:fs';

test('passing test', async ({}, testInfo) => {
  const p = testInfo.outputPath('pass-artifact.txt');
  fs.writeFileSync(p, 'ok');
  expect(1).toBe(1);
});

test('failing test', async ({}, testInfo) => {
  const p = testInfo.outputPath('fail-artifact.txt');
  fs.writeFileSync(p, 'boom');
  expect(1).toBe(2);
});
"#,
    );

    let find_artifacts = |dir: &Path| -> (bool, bool) {
        let mut has_pass = false;
        let mut has_fail = false;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if p.join("pass-artifact.txt").exists() {
                        has_pass = true;
                    }
                    if p.join("fail-artifact.txt").exists() {
                        has_fail = true;
                    }
                }
            }
        }
        (has_pass, has_fail)
    };

    // 1. preserveOutput: 'always'
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  outputDir: './out-always',
  preserveOutput: 'always',
});
"#,
    );
    let (ok, report, _) = env.test_json(&[]);
    assert!(!ok);
    assert_eq!(report["stats"]["passed"], 1);
    assert_eq!(report["stats"]["failed"], 1);
    assert_eq!(
        find_artifacts(&env.project_dir.join("out-always")),
        (true, true),
        "always preserves both passed and failed output dirs"
    );

    // 2. preserveOutput: 'failures-only'
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  outputDir: './out-failures',
  preserveOutput: 'failures-only',
});
"#,
    );
    let (ok, _, _) = env.test_json(&[]);
    assert!(!ok);
    assert_eq!(
        find_artifacts(&env.project_dir.join("out-failures")),
        (false, true),
        "failures-only deletes passed output dir and keeps failed output dir"
    );

    // 3. preserveOutput: 'never'
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  outputDir: './out-never',
  preserveOutput: 'never',
});
"#,
    );
    let (ok, _, _) = env.test_json(&[]);
    assert!(!ok);
    assert_eq!(
        find_artifacts(&env.project_dir.join("out-never")),
        (false, false),
        "never deletes both passed and failed output dirs"
    );
}

#[test]
fn metadata_and_capture_git_info_in_json_report_and_worker_config() {
    let env = RunnerEnv::new("metadata-git");
    git(&env.project_dir, &["init", "-b", "main"]);
    git(&env.project_dir, &["config", "user.name", "Test Author"]);
    git(&env.project_dir, &["config", "user.email", "author@example.com"]);
    env.write("README.md", "hello\n");
    git(&env.project_dir, &["add", "README.md"]);
    git(&env.project_dir, &["commit", "-m", "initial commit"]);
    // Create an uncommitted change so `captureGitInfo.diff` has content.
    env.write("README.md", "hello\nmodified line\n");

    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  metadata: { suite: 'smoke', version: 7 },
  captureGitInfo: { commit: true, diff: true },
});
"#,
    );
    env.write(
        "e2e/meta.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

let seenMeta: Record<string, unknown> | undefined;
test.beforeAll(async ({}, workerInfo) => {
  seenMeta = workerInfo.config.metadata;
});

test('sees config metadata and git info', async () => {
  expect(seenMeta?.suite).toBe('smoke');
  expect(seenMeta?.version).toBe(7);
  expect((seenMeta?.gitCommit as { subject?: string })?.subject).toBe('initial commit');
  expect(String(seenMeta?.gitDiff ?? '')).toContain('modified line');
});
"#,
    );

    let (ok, report, text) = env.test_json(&[]);
    assert!(ok, "test failed:\n{text}");
    assert_eq!(report["stats"]["passed"], 1, "{report:#}");
    let md = &report["config"]["metadata"];
    assert_eq!(md["suite"], "smoke", "{report:#}");
    assert_eq!(md["version"], 7, "{report:#}");
    assert_eq!(md["gitCommit"]["subject"], "initial commit", "{report:#}");
    assert_eq!(md["gitCommit"]["author"]["name"], "Test Author", "{report:#}");
    assert_eq!(md["gitCommit"]["author"]["email"], "author@example.com", "{report:#}");
    assert_eq!(md["gitCommit"]["branch"], "main", "{report:#}");
    assert!(md["gitCommit"]["hash"].as_str().unwrap_or("").len() == 40);
    assert!(md["gitCommit"]["timestamp"].as_i64().unwrap_or(0) > 0);
    assert!(
        md["gitDiff"].as_str().unwrap_or("").contains("modified line"),
        "expected gitDiff to contain modified line: {md:#}"
    );

    // Explicit `commit: false, diff: false` suppresses git capture even under CI=1.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  metadata: { suite: 'smoke' },
  captureGitInfo: { commit: false, diff: false },
});
"#,
    );
    env.write(
        "e2e/meta.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
test('plain', async () => { expect(1).toBe(1); });
"#,
    );
    let (ok2, report2, text2) = env.test_json_env(&[], &[("CI", "1")]);
    assert!(ok2, "CI disabled git info failed:\n{text2}");
    assert_eq!(report2["config"]["metadata"]["suite"], "smoke");
    assert!(report2["config"]["metadata"]["gitCommit"].is_null());
    assert!(report2["config"]["metadata"]["gitDiff"].is_null());

    // Omitted `captureGitInfo`: captures commit when CI=1, omits when CI is unset.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
});
"#,
    );
    let (ok_local, report_local, _) = env.test_json(&[]);
    assert!(ok_local);
    assert!(report_local["config"]["metadata"]["gitCommit"].is_null());

    let (ok_ci, report_ci, _) = env.test_json_env(&[], &[("CI", "1")]);
    assert!(ok_ci);
    assert_eq!(report_ci["config"]["metadata"]["gitCommit"]["subject"], "initial commit");
    assert!(report_ci["config"]["metadata"]["gitDiff"].is_null());
}

#[test]
fn tsconfig_resolves_paths_baseurl_extends_and_rejects_missing_file() {
    let env = RunnerEnv::new("tsconfig");
    env.write(
        "tsconfig.base.json",
        r#"{
  // JSONC comment in base tsconfig
  "compilerOptions": {
    "baseUrl": "./src",
    "paths": {
      "@base/*": ["base/*"],
    }
  }
}
"#,
    );
    env.write(
        "tsconfig.e2e.json",
        r#"{
  "extends": "./tsconfig.base.json",
  /* block comment */
  "compilerOptions": {
    "paths": {
      "@helpers/*": ["helpers/*"],
      "@answer": ["constants/answer.ts"],
    },
  },
}
"#,
    );
    env.write(
        "src/helpers/greet.ts",
        "export function greet(name: string): string { return `hi ${name}`; }\n",
    );
    env.write(
        "src/constants/answer.ts",
        "export const ANSWER = 42;\n",
    );
    env.write(
        "src/util/math.ts",
        "export const add = (a: number, b: number): number => a + b;\n",
    );
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  tsconfig: './tsconfig.e2e.json',
});
"#,
    );
    env.write(
        "e2e/alias.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import { greet } from '@helpers/greet';
import { ANSWER } from '@answer';
import { add } from 'util/math';

test('resolves tsconfig paths and baseUrl', async () => {
  expect(greet('playright')).toBe('hi playright');
  expect(ANSWER).toBe(42);
  expect(add(20, 22)).toBe(42);
});
"#,
    );

    let (ok, report, text) = env.test_json(&[]);
    assert!(ok, "tsconfig alias test failed:\n{text}");
    assert_eq!(report["stats"]["passed"], 1, "{report:#}");

    // Non-existent tsconfig fails cleanly with an explicit error.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  tsconfig: './does-not-exist.tsconfig.json',
});
"#,
    );
    let out = env.run_with_env(&["test", "--json"], &[]);
    assert!(!out.status.success(), "expected failure for missing tsconfig");
    let err_text = RunnerEnv::text(&out);
    assert!(
        err_text.contains("tsconfig file does not exist"),
        "expected clear error message, got:\n{err_text}"
    );
}

#[test]
fn config_helpers_can_extend_tests_but_cannot_register_hooks() {
    let env = RunnerEnv::new("config-hooks");
    env.write("playright.config.ts", "import './helper.ts'; export default {};");
    env.write("example.spec.ts", "import { test } from './helper.ts'; test('example', () => {});");
    let helper = "import { test as base } from '@crewkit/playright'; export const test = base.extend({});";
    for hook in ["beforeAll", "afterAll", "beforeEach", "afterEach"] {
        env.write("helper.ts", &format!("{helper} test.{hook}(() => {{}});"));
        let output = env.run_with_env(&["test", "--list"], &[]);
        let text = RunnerEnv::text(&output);
        assert!(!output.status.success(), "{text}");
        assert!(text.contains(&format!("did not expect test.{hook}()")), "{text}");
    }
    env.write("helper.ts", helper);
    let output = env.run_with_env(&["test", "--list"], &[]);
    let text = RunnerEnv::text(&output);
    assert!(output.status.success() && text.contains("example"), "{text}");
}
