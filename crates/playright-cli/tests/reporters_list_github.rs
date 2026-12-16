//! Integration tests for issues #68 (`list` reporter) and #70 (`github` reporter).
//!
//! None of these specs opens a page. Run with `--test-threads=1`, as CI does.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-r-{name}-{}-{id}", std::process::id()));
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

/// Issue #68: the `list` reporter prints one line per test as it finishes (streaming),
/// followed by failure details and Playwright-style summary counts.
#[test]
fn test_list_reporter_streams_and_summarizes() {
    let env = RunnerEnv::new("list");
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n  testDir: './e2e',\n  workers: 1,\n  retries: 1,\n  reporter: 'list',\n});\n",
    );
    env.write(
        "e2e/suite.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.describe('auth', () => {
  test('passes cleanly', async () => {
    expect(1).toBe(1);
  });

  test('flaky once', async ({}, testInfo) => {
    expect(testInfo.retry).toBe(1);
  });

  test.skip('skipped case', async () => {
    expect(1).toBe(2);
  });

  test('always fails', async () => {
    expect('actual').toBe('expected');
  });
});
"#,
    );

    let out = env.run(&["test"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));

    // Per-test lines use Playwright's `list` symbols and relative file:line › suite › title.
    assert!(
        stdout.contains("✓  1 [chromium] › e2e/suite.spec.ts:4 › auth › passes cleanly ("),
        "missing pass line:\n{stdout}"
    );
    assert!(
        stdout.contains("✓  2 [chromium] › e2e/suite.spec.ts:8 › auth › flaky once (retry #1) ("),
        "missing flaky line:\n{stdout}"
    );
    assert!(
        stdout.contains("-  3 [chromium] › e2e/suite.spec.ts:12 › auth › skipped case"),
        "missing skip line:\n{stdout}"
    );
    assert!(
        stdout.contains("✘  4 [chromium] › e2e/suite.spec.ts:16 › auth › always fails ("),
        "missing fail line:\n{stdout}"
    );
    // Must NOT fall back to the `terminal` reporter's `PASS  ` / `FAIL  ` lines.
    assert!(!stdout.contains("  PASS  "), "list reporter must not print terminal report:\n{stdout}");

    // Failure details & summary counts at the end.
    assert!(stdout.contains("  1) [chromium] › e2e/suite.spec.ts:16 › auth › always fails"), "{stdout}");
    assert!(stdout.contains("  1 failed"), "{stdout}");
    assert!(stdout.contains("  1 flaky"), "{stdout}");
    assert!(stdout.contains("  1 skipped"), "{stdout}");
    assert!(stdout.contains("  1 passed ("), "{stdout}");

    // Next to a JSON report on stdout, `list` writes to stderr so stdout stays parseable JSON.
    env.write(
        "json-list.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n  testDir: './e2e',\n  workers: 1,\n  retries: 1,\n  reporter: [['list'], ['json']],\n});\n",
    );
    let out = env.run(&["test", "--config", "json-list.config.ts"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("✓  1 "), "list lines must not corrupt JSON stdout:\n{stdout}");
    assert!(stderr.contains("✓  1 [chromium] › e2e/suite.spec.ts:4 › auth › passes cleanly"), "{stderr}");
    let start = stdout.find("{\n  \"stats\"").expect("JSON report on stdout");
    let report: Value = serde_json::from_str(&stdout[start..]).expect("valid JSON report");
    assert_eq!(report["stats"]["failed"], 1);
}

/// Issue #68: verify `list` truly streams lines as each test completes rather than buffering until
/// the entire suite ends.
#[test]
fn test_list_reporter_emits_lines_before_later_tests_finish() {
    let env = RunnerEnv::new("str");
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n  testDir: './e2e',\n  workers: 1,\n  reporter: 'list',\n});\n",
    );
    env.write(
        "e2e/stream.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('first fast test', async () => {
  expect(1).toBe(1);
});

test('second slow test', async () => {
  await new Promise((r) => setTimeout(r, 450));
  expect(2).toBe(2);
});
"#,
    );

    let mut child = env
        .command(&["test"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright test");

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_handle = std::thread::spawn(move || {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut s).ok();
        s
    });
    let reader = BufReader::new(stdout);
    let mut all_out = String::new();
    let mut first_seen_at: Option<Instant> = None;
    let mut second_seen_at: Option<Instant> = None;
    for line in reader.lines() {
        let line = line.unwrap();
        all_out.push_str(&line);
        all_out.push('\n');
        if line.contains("first fast test") && first_seen_at.is_none() {
            first_seen_at = Some(Instant::now());
        } else if line.contains("second slow test") && second_seen_at.is_none() {
            second_seen_at = Some(Instant::now());
        }
    }
    let status = child.wait().unwrap();
    let err_str = stderr_handle.join().unwrap();
    assert!(status.success(), "stdout:\n{all_out}\nstderr:\n{err_str}");

    let t1 = first_seen_at.expect("first test line was emitted");
    let t2 = second_seen_at.expect("second test line was emitted");
    let gap_ms = t2.saturating_duration_since(t1).as_millis();
    assert!(
        gap_ms >= 200,
        "expected first test line to stream well before second test finished (gap was {gap_ms}ms)"
    );
}

/// Issue #70: the `github` reporter emits `::error` for failures, `::warning` for flaky tests,
/// and `::notice` for slow tests (controlled by `reportSlowTests`), with proper property escaping.
#[test]
fn test_github_reporter_error_warning_and_notice_annotations() {
    let env = RunnerEnv::new("gh");
    env.write(
        "e2e/mixed.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('slow: pass, ok', async () => {
  await new Promise((r) => setTimeout(r, 1800));
  expect(1).toBe(1);
});

test('flaky: case', async ({}, testInfo) => {
  expect(testInfo.retry).toBe(1);
});

test('broken: case', async () => {
  expect(10).toBe(20);
});
"#,
    );
    let write_cfg = |name: &str, reporter: &str, slow: &str| {
        env.write(
            name,
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './e2e',\n  workers: 1,\n  retries: 1,\n  \
                 reporter: {reporter},\n  {slow}\n}});\n"
            ),
        );
    };
    write_cfg(
        "full.config.ts",
        "[['list'], ['github']]",
        "reportSlowTests: { threshold: 1500, max: 5 },",
    );
    write_cfg(
        "no-slow.config.ts",
        "[['github']]",
        "reportSlowTests: null,",
    );
    write_cfg(
        "json.config.ts",
        "[['github'], ['json']]",
        "reportSlowTests: { threshold: 1500, max: 5 },",
    );

    let run = |cfg: &str| {
        env.command(&["test", "--config", cfg])
            .env("CI", "1")
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_WORKSPACE", &env.project_dir)
            .output()
            .expect("failed to execute playright")
    };

    // 1. `[['list'], ['github']]` with `reportSlowTests`: emits list lines + ::error + ::warning + ::notice.
    let out = run("full.config.ts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    assert!(stdout.contains("✓  1 [chromium] › e2e/mixed.spec.ts:3 › slow: pass, ok"), "{}", RunnerEnv::text(&out));
    assert!(!stdout.contains("  PASS  "), "should use list reporter without duplicating terminal:\n{stdout}");

    let errors: Vec<&str> = stdout.lines().filter(|l| l.starts_with("::error ")).collect();
    let warnings: Vec<&str> = stdout.lines().filter(|l| l.starts_with("::warning ")).collect();
    let notices: Vec<&str> = stdout.lines().filter(|l| l.starts_with("::notice ")).collect();

    assert_eq!(errors.len(), 1, "expected 1 ::error:\n{stdout}");
    assert!(
        errors[0].contains("file=e2e/mixed.spec.ts,line=13,")
            && errors[0].contains("title=[chromium] › e2e/mixed.spec.ts%3A12 › broken%3A case::"),
        "unexpected ::error: {}",
        errors[0]
    );

    assert_eq!(warnings.len(), 1, "expected 1 ::warning for flaky test:\n{stdout}");
    assert!(
        warnings[0].starts_with(
            "::warning file=e2e/mixed.spec.ts,line=8,title=[chromium] › e2e/mixed.spec.ts%3A8 › flaky%3A case::Flaky test: passed on retry #1 ("
        ),
        "unexpected ::warning: {}",
        warnings[0]
    );

    assert_eq!(notices.len(), 1, "expected 1 ::notice for slow test:\n{stdout}");
    assert!(
        notices[0].starts_with(
            "::notice file=e2e/mixed.spec.ts,line=3,title=[chromium] › e2e/mixed.spec.ts%3A3 › slow%3A pass%2C ok::Slow test took "
        ) && notices[0].contains("(threshold 1.5s)"),
        "unexpected ::notice: {}",
        notices[0]
    );

    // 2. `reportSlowTests: null` disables ::notice while keeping ::error and ::warning.
    let out = run("no-slow.config.ts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    assert_eq!(stdout.lines().filter(|l| l.starts_with("::error ")).count(), 1, "{stdout}");
    assert_eq!(stdout.lines().filter(|l| l.starts_with("::warning ")).count(), 1, "{stdout}");
    assert_eq!(stdout.lines().filter(|l| l.starts_with("::notice ")).count(), 0, "{stdout}");

    // 3. `[['github'], ['json']]` routes all ::error / ::warning / ::notice to stderr.
    let out = run("json.config.ts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.lines().any(|l| l.starts_with("::")), "stdout holds JSON:\n{stdout}");
    assert_eq!(stderr.lines().filter(|l| l.starts_with("::error ")).count(), 1, "{stderr}");
    assert_eq!(stderr.lines().filter(|l| l.starts_with("::warning ")).count(), 1, "{stderr}");
    assert_eq!(stderr.lines().filter(|l| l.starts_with("::notice ")).count(), 1, "{stderr}");
    let start = stdout.find("{\n  \"stats\"").expect("JSON report on stdout");
    let report: Value = serde_json::from_str(&stdout[start..]).expect("valid JSON report");
    assert_eq!(report["stats"]["failed"], 1);
}
