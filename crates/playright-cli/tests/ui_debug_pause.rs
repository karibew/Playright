//! Integration tests for GitHub issue #74:
//! - `page.pause()` non-interactive headless no-op & `PLAYRIGHT_PAUSE_FILE` resume
//! - `playright test --debug` (workers=1, timeout=0, PWDEBUG=1, PLAYRIGHT_HEADED=1)
//! - `playright codegen` CLI parsing & flag validation
//! - `playright test --ui` local HTTP server, dashboard, `/api/health`, `/api/tests`, `/api/status`

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "pr-uidebug-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        Self {
            runtime_dir,
            project_dir,
        }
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
            .env_remove("PLAYRIGHT_HEADED")
            .env_remove("PWDEBUG")
            .env_remove("PLAYRIGHT_PAUSE_FILE");
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_get(port: u16, path: &str) -> (u16, String, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("connect to UI Mode server");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response for {path}:\n{raw}"));
    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

#[test]
fn page_pause_non_interactive_headless_is_noop() {
    let env = RunnerEnv::new("pause-noop");
    env.write(
        "tests/pause.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('pause returns immediately in headless non-interactive mode', async ({ page }) => {
  await page.setContent('<h1>Hello Pause</h1>');
  await page.pause();
  await expect(page.locator('h1')).toHaveText('Hello Pause');
});
"#,
    );

    let out = env
        .command(&["test", "--json"])
        .env("CI", "1")
        .output()
        .expect("run playright test");
    let combined = RunnerEnv::text(&out);
    assert!(
        out.status.success(),
        "expected pause() no-op test to pass:\n{combined}"
    );
    assert!(
        combined.contains("page.pause() skipped in non-interactive headless mode"),
        "expected non-interactive pause notice in output:\n{combined}"
    );
}

#[test]
fn page_pause_resumes_via_pause_file() {
    let env = RunnerEnv::new("pause-file");
    let pause_file = env.project_dir.join("resume.signal");
    let marker_file = env.project_dir.join("after_pause.txt");
    let marker_json = serde_json::to_string(&marker_file.to_string_lossy().to_string()).unwrap();

    env.write(
        "tests/pause-file.spec.ts",
        &format!(
            r#"
import fs from 'node:fs';
import {{ test }} from '@crewkit/playright';

test('pause waits for PLAYRIGHT_PAUSE_FILE', async ({{ page }}) => {{
  await page.setContent('<p>Paused page</p>');
  await page.pause();
  fs.writeFileSync({marker_json}, 'resumed');
}});
"#
        ),
    );

    let mut child = ChildGuard(
        env.command(&["test"])
            .env("PLAYRIGHT_PAUSE_FILE", &pause_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn playright test"),
    );

    let stderr = child.0.stderr.take().expect("stderr pipe");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let stderr_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut all = String::new();
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            all.push_str(&line);
            let _ = tx.send(line.clone());
            line.clear();
        }
        all
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_paused = false;
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            if line.contains("[playright] Paused at") {
                saw_paused = true;
                break;
            }
        }
        if let Ok(Some(_)) = child.0.try_wait() {
            break;
        }
    }

    assert!(saw_paused, "expected test to log `[playright] Paused at`");
    assert!(
        !marker_file.exists(),
        "test must remain paused until resume signal file is created"
    );

    std::fs::write(&pause_file, "resume\n").unwrap();

    let status = child.0.wait().expect("wait for playright test");
    let stderr_all = stderr_thread.join().unwrap_or_default();
    assert!(
        status.success(),
        "expected paused test to exit 0 after resume:\n{stderr_all}"
    );
    assert_eq!(
        std::fs::read_to_string(&marker_file).unwrap_or_default(),
        "resumed"
    );
}

#[test]
fn test_debug_flag_sets_pwdebug_single_worker_and_zero_timeout() {
    let env = RunnerEnv::new("debug-flag");
    env.write(
        "playright.config.ts",
        r#"
export default {
  workers: 4,
  timeout: 5000,
};
"#,
    );
    env.write(
        "tests/debug-env.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('debug mode propagates PWDEBUG, headed, worker=1, timeout=0', async ({}, testInfo) => {
  expect(process.env.PWDEBUG).toBe('1');
  expect(process.env.PLAYRIGHT_HEADED).toBe('1');
  expect(testInfo.timeout).toBe(0);
  expect(testInfo.workerIndex).toBe(0);
});
"#,
    );

    let out = env.run(&["test", "--debug", "--json"]);
    let combined = RunnerEnv::text(&out);
    assert!(
        out.status.success(),
        "expected `playright test --debug` to succeed:\n{combined}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
        panic!("missing JSON report in output:\n{combined}");
    });
    let report: Value = serde_json::from_str(&stdout[start..]).expect("parse JSON report");
    assert_eq!(report["stats"]["passed"], 1);
    assert_eq!(report["stats"]["failed"], 0);
}

#[test]
fn codegen_cli_help_and_validation() {
    let env = RunnerEnv::new("codegen-cli");

    let help = env.run(&["codegen", "--help"]);
    let help_text = RunnerEnv::text(&help);
    assert!(help.status.success(), "codegen --help failed:\n{help_text}");
    assert!(help_text.contains("--output"));
    assert!(help_text.contains("--browser"));
    assert!(help_text.contains("--viewport-size"));
    assert!(help_text.contains("--target"));

    let bad_browser = env.run(&["codegen", "--browser", "firefox"]);
    assert!(!bad_browser.status.success());
    assert!(RunnerEnv::text(&bad_browser).contains("unsupported --browser"));

    let bad_target = env.run(&["codegen", "--target", "python"]);
    assert!(!bad_target.status.success());
    assert!(RunnerEnv::text(&bad_target).contains("unsupported --target"));

    let bad_vp = env.run(&["codegen", "--viewport-size", "invalid"]);
    assert!(!bad_vp.status.success());
}

#[test]
fn test_ui_mode_serves_dashboard_and_lists_tests() {
    let env = RunnerEnv::new("ui-mode");
    env.write(
        "tests/alpha.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
test('alpha passes', async () => { expect(1 + 1).toBe(2); });
"#,
    );
    env.write(
        "tests/beta.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
test('beta passes', async () => { expect(2 + 2).toBe(4); });
"#,
    );

    let mut child = ChildGuard(
        env.command(&[
            "test",
            "--ui",
            "--ui-host",
            "127.0.0.1",
            "--ui-port",
            "0",
        ])
        .env("PLAYRIGHT_UI_NO_OPEN", "1")
        .env("CI", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright test --ui"),
    );

    let stdout = child.0.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read UI listening line");
    assert!(n > 0, "UI Mode exited before printing listening URL");
    assert!(
        line.contains("http://127.0.0.1:"),
        "unexpected UI Mode banner: {line}"
    );
    let port_str = line
        .split("http://127.0.0.1:")
        .nth(1)
        .unwrap()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap();
    let port: u16 = port_str
        .parse()
        .unwrap_or_else(|e| panic!("failed to parse port from '{line}': {e}"));

    let (status_root, head_root, body_root) = http_get(port, "/");
    assert_eq!(status_root, 200);
    assert!(head_root.contains("Content-Security-Policy:"));
    assert!(body_root.contains("PlayRight — UI Mode"));

    let (status_health, _, body_health) = http_get(port, "/api/health");
    assert_eq!(status_health, 200);
    let health: Value = serde_json::from_str(&body_health).expect("parse health JSON");
    assert_eq!(health["ok"], true);
    assert_eq!(health["port"], port);

    let (status_tests, _, body_tests) = http_get(port, "/api/tests");
    assert_eq!(status_tests, 200, "unexpected /api/tests body: {body_tests}");
    let listed: Value = serde_json::from_str(&body_tests).expect("parse /api/tests JSON");
    assert_eq!(listed["total"], 2, "expected 2 listed tests: {listed:#}");

    let (status_st, _, body_st) = http_get(port, "/api/status");
    assert_eq!(status_st, 200);
    let st: Value = serde_json::from_str(&body_st).expect("parse /api/status JSON");
    assert_eq!(st["running"], false);
}
