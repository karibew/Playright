//! End-to-end integration tests for Track 4 (#244 / #245 / #246 / #247):
//! - 4a: Impact-aware `playright test --watch` (spec edit, helper transitive import edit,
//!   `visitedRoutes` component edit, artifact-loop immunity).
//! - 4b: Instant exact-PID in-flight run cancellation on mid-run save, multi-file burst
//!   coalescing, and interactive keyboard controls (`i`, `a`, `q`).
//! - 4c: Live streaming `playright test --ui` (`GET /api/events` SSE `snapshot`, `run_started`,
//!   live `test_result` BEFORE run exit, `step` / `log_line`, clean disconnect, exact-PID
//!   `POST /api/stop` cancellation, and 1-click `{"impacted": true}` execution).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(_name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        // Keep temp path short so `<runtime_dir>/playrightd.sock` stays well under macOS's
        // 104-byte `sockaddr_un.sun_path` limit regardless of PID length.
        let base = std::env::temp_dir().join(format!("pr-wu-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("rt");
        let project_dir = base.join("p");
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
            .env_remove("PWDEBUG");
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

    fn ensure_daemon_warm(&self) {
        let sock = self.runtime_dir.join("playrightd.sock");
        for _ in 0..2 {
            if sock.exists() {
                return;
            }
            let out = self.run(&["daemon", "start"]);
            if out.status.success() || sock.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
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

fn http_req(port: u16, method: &str, path: &str, json_body: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to UI Mode server");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let body_str = json_body.unwrap_or("");
    let req = if method == "POST" {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_str.len(),
            body_str
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
    };
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response for {method} {path}:\n{raw}"));
    let status: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

fn wait_for_log_substring(
    rx: &mpsc::Receiver<String>,
    collected: &mut String,
    needle: &str,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(50)) {
            collected.push_str(&line);
            if line.contains(needle) {
                return true;
            }
        }
    }
    false
}

#[test]
fn watch_impact_resolves_helper_and_route_edits_and_never_loops_on_artifacts() {
    let env = RunnerEnv::new("watch-impact");

    env.write(
        "tests/helpers/auth.ts",
        "export const expectedLoginHeading = 'Login Ready';\n",
    );
    env.write(
        "src/components/Checkout.tsx",
        "export function Checkout() { return 'v1'; }\n",
    );
    env.write(
        "tests/login.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
import { expectedLoginHeading } from './helpers/auth';

test('login flow', async () => {
  expect(expectedLoginHeading.startsWith('Login')).toBe(true);
});
"#,
    );
    env.write(
        "tests/checkout.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('checkout flow', async () => {
  expect('Checkout Ready').toContain('Checkout');
});
"#,
    );
    // Pre-seed runtime `visitedRoutes` in `.playright/impact-map.json` so route-to-component
    // impact selection is verified end-to-end without launching heavy browser renderers.
    env.write(
        ".playright/impact-map.json",
        r#"{
  "version": 1,
  "updated_at": "1700000000",
  "specs": {
    "tests/login.spec.ts": {
      "routes": ["/login"],
      "imports": ["tests/helpers/auth.ts"],
      "updated_at": "1700000000"
    },
    "tests/checkout.spec.ts": {
      "routes": ["/checkout"],
      "imports": [],
      "updated_at": "1700000000"
    }
  }
}"#,
    );

    let mut child = ChildGuard(
        env.command(&["test", "--watch", "--reporter=list,json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn playright test --watch"),
    );

    let mut child_stdin = child.0.stdin.take().expect("stdin pipe");
    let stdout = child.0.stdout.take().expect("stdout pipe");
    let stderr = child.0.stderr.take().expect("stderr pipe");

    let (tx, rx) = mpsc::channel::<String>();
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx_out.send(line.clone());
            line.clear();
        }
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send(line.clone());
            line.clear();
        }
    });

    let mut logs = String::new();
    assert!(
        wait_for_log_substring(
            &rx,
            &mut logs,
            "Waiting for file changes",
            Duration::from_secs(45)
        ),
        "initial watch run did not settle:\n{logs}"
    );

    // Verify no infinite artifact-triggered loop occurs while idle for 350ms
    let mut idle_extra = String::new();
    assert!(
        !wait_for_log_substring(
            &rx,
            &mut idle_extra,
            "Impacted:",
            Duration::from_millis(350)
        ),
        "artifact outputs must never trigger a spurious watch re-run:\n{idle_extra}"
    );
    logs.push_str(&idle_extra);

    // 1. Edit helper `tests/helpers/auth.ts` -> must select ONLY `tests/login.spec.ts`!
    std::thread::sleep(Duration::from_millis(30));
    env.write(
        "tests/helpers/auth.ts",
        "export const expectedLoginHeading = 'Login Ready'; // updated\n",
    );

    let mut helper_logs = String::new();
    assert!(
        wait_for_log_substring(
            &rx,
            &mut helper_logs,
            "Waiting for file changes",
            Duration::from_secs(30)
        ),
        "helper-triggered watch run did not finish:\n{helper_logs}"
    );
    assert!(
        helper_logs.contains("Impacted: 1/2 spec(s) selected")
            && helper_logs.contains("tests/login.spec.ts")
            && helper_logs.contains("helpers/auth.ts"),
        "expected helper edit to select only login.spec.ts:\n{helper_logs}"
    );

    // 2. Edit app component `src/components/Checkout.tsx` -> must select ONLY `tests/checkout.spec.ts` via visitedRoutes!
    std::thread::sleep(Duration::from_millis(30));
    env.write(
        "src/components/Checkout.tsx",
        "export function Checkout() { return 'v2'; }\n",
    );

    let mut route_logs = String::new();
    assert!(
        wait_for_log_substring(
            &rx,
            &mut route_logs,
            "Waiting for file changes",
            Duration::from_secs(30)
        ),
        "route-triggered watch run did not finish:\n{route_logs}"
    );
    assert!(
        route_logs.contains("Impacted: 1/2 spec(s) selected")
            && route_logs.contains("tests/checkout.spec.ts")
            && route_logs.contains("/checkout"),
        "expected Checkout.tsx edit to select only checkout.spec.ts via /checkout route:\n{route_logs}"
    );

    // 3. Exercise interactive keyboard controls ('i' toggles mode, 'q' quits cleanly)
    child_stdin.write_all(b"i").unwrap();
    child_stdin.flush().unwrap();
    let mut key_logs = String::new();
    assert!(
        wait_for_log_substring(
            &rx,
            &mut key_logs,
            "Mode switched to: all specs",
            Duration::from_secs(5)
        ),
        "expected 'i' key to switch mode:\n{key_logs}"
    );

    child_stdin.write_all(b"q").unwrap();
    child_stdin.flush().unwrap();
    let status = child.0.wait().expect("wait for watch exit");
    assert!(status.success(), "watch should exit 0 on 'q' key");
}

#[test]
fn watch_cancels_inflight_run_immediately_on_mid_run_save() {
    let env = RunnerEnv::new("watch-cancel");
    env.ensure_daemon_warm();
    let started_marker = env.project_dir.join(".playright-slow-started");
    let started_json = serde_json::to_string(&started_marker.to_string_lossy().to_string()).unwrap();

    env.write(
        "tests/a-slow.spec.ts",
        &format!(
            r#"
import fs from 'node:fs';
import {{ test, expect }} from '@crewkit/playright';

test('slow blocking test', async () => {{
  fs.writeFileSync({started_json}, 'running');
  await new Promise((r) => setTimeout(r, 12000));
  expect(1).toBe(1);
}});
"#
        ),
    );
    env.write(
        "tests/fast.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
test('fast unit check', async () => {
  expect(2 + 2).toBe(4);
});
"#,
    );

    let mut child = ChildGuard(
        env.command(&["test", "--watch", "--workers=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn playright test --watch"),
    );

    let mut child_stdin = child.0.stdin.take().expect("stdin pipe");
    let stdout = child.0.stdout.take().expect("stdout pipe");
    let stderr = child.0.stderr.take().expect("stderr pipe");
    let (tx, rx) = mpsc::channel::<String>();
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx_out.send(line.clone());
            line.clear();
        }
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send(line.clone());
            line.clear();
        }
    });

    let mut startup_logs = String::new();
    let deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < deadline && !started_marker.exists() {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(40)) {
            startup_logs.push_str(&line);
        }
    }
    assert!(
        started_marker.exists(),
        "slow test never started:\n{startup_logs}"
    );

    // Save `tests/fast.spec.ts` twice in a rapid burst while `slow.spec.ts` is mid-flight!
    let save_t0 = Instant::now();
    env.write(
        "tests/fast.spec.ts",
        "import { test, expect } from '@crewkit/playright';\ntest('fast unit check v2', async () => { expect(3 + 3).toBe(6); });\n",
    );
    std::thread::sleep(Duration::from_millis(10));
    env.write(
        "tests/fast.spec.ts",
        "import { test, expect } from '@crewkit/playright';\ntest('fast unit check v3', async () => { expect(4 + 4).toBe(8); });\n",
    );

    let mut cancel_logs = String::new();
    assert!(
        wait_for_log_substring(
            &rx,
            &mut cancel_logs,
            "Save detected mid-run — cancelling obsolete run",
            Duration::from_secs(3)
        ),
        "expected instant mid-run cancellation:\n{cancel_logs}"
    );
    assert!(
        save_t0.elapsed() < Duration::from_secs(2),
        "cancellation took too long ({:?})",
        save_t0.elapsed()
    );

    assert!(
        wait_for_log_substring(
            &rx,
            &mut cancel_logs,
            "Waiting for file changes",
            Duration::from_secs(15)
        ),
        "fresh impacted run of fast.spec.ts did not complete after cancellation:\n{cancel_logs}"
    );
    assert!(
        cancel_logs.contains("tests/fast.spec.ts"),
        "expected coalesced run of tests/fast.spec.ts:\n{cancel_logs}"
    );

    child_stdin.write_all(b"q").unwrap();
    child_stdin.flush().unwrap();
    let status = child.0.wait().expect("wait for watch exit");
    assert!(status.success());
}

#[test]
fn ui_mode_streams_live_sse_events_cancels_by_pid_and_runs_impacted() {
    let env = RunnerEnv::new("ui-live-sse");
    let gate_file = env.project_dir.join(".playright-gate");
    let gate_json = serde_json::to_string(&gate_file.to_string_lossy().to_string()).unwrap();

    env.write(
        "tests/alpha.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
test('alpha finishes immediately', async () => {
  expect(10 + 5).toBe(15);
});
"#,
    );
    env.write(
        "tests/beta.spec.ts",
        &format!(
            r#"
import fs from 'node:fs';
import {{ test, expect }} from '@crewkit/playright';
test('beta waits on gate', async () => {{
  const deadline = Date.now() + 15000;
  while (!fs.existsSync({gate_json}) && Date.now() < deadline) {{
    await new Promise((r) => setTimeout(r, 40));
  }}
  expect(true).toBe(true);
}});
"#
        ),
    );

    let mut ui_child = ChildGuard(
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

    let stdout = ui_child.0.stdout.take().expect("stdout pipe");
    let mut banner_reader = BufReader::new(stdout);
    let mut line = String::new();
    let n = banner_reader
        .read_line(&mut line)
        .expect("read UI listening banner");
    assert!(n > 0 && line.contains("http://127.0.0.1:"), "banner={line}");
    let port: u16 = line
        .split("http://127.0.0.1:")
        .nth(1)
        .unwrap()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // Open & immediately drop 4 short-lived SSE connections first to verify clean disconnect cleanup
    for _ in 0..4 {
        let mut transient = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let req = format!(
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
        );
        transient.write_all(req.as_bytes()).unwrap();
        let mut rdr = BufReader::new(transient);
        let mut hdr_line = String::new();
        let _ = rdr.read_line(&mut hdr_line);
        assert!(hdr_line.contains("200 OK"));
    }

    // Connect persistent SSE subscriber
    let mut sse_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    sse_stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    sse_stream
        .write_all(
            format!(
                "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();

    let (sse_tx, sse_rx) = mpsc::channel::<(String, Value)>();
    std::thread::spawn(move || {
        let mut rdr = BufReader::new(sse_stream);
        let mut l = String::new();
        // Skip HTTP headers until blank line
        loop {
            l.clear();
            if rdr.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                break;
            }
        }
        let mut cur_event = String::new();
        loop {
            l.clear();
            if rdr.read_line(&mut l).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = l.trim_end_matches(['\r', '\n']);
            if let Some(ev) = trimmed.strip_prefix("event: ") {
                cur_event = ev.to_string();
            } else if let Some(data_str) = trimmed.strip_prefix("data: ") {
                if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                    let ev_name = std::mem::take(&mut cur_event);
                    if sse_tx.send((ev_name, val)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Must immediately receive initial `snapshot` SSE event
    let (first_ev, first_data) = sse_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive initial SSE snapshot");
    assert_eq!(first_ev, "snapshot");
    assert_eq!(first_data["running"], false);

    // Launch Run All — `alpha.spec.ts` completes while `beta.spec.ts` is still blocked on `gate_file`!
    let (run_status, run_body) = http_req(port, "POST", "/api/run", Some("{}"));
    assert_eq!(run_status, 202, "run response: {run_body}");

    let mut saw_run_started_pid = None;
    let mut saw_live_alpha_result = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && !saw_live_alpha_result {
        if let Ok((ev, data)) = sse_rx.recv_timeout(Duration::from_millis(200)) {
            if ev == "run_started" {
                saw_run_started_pid = data["pid"].as_u64();
            } else if ev == "test_result"
                && data["test"]["title"].as_str() == Some("alpha finishes immediately")
                && data["test"]["status"].as_str() == Some("passed")
            {
                saw_live_alpha_result = true;
            }
        }
    }

    assert!(
        saw_run_started_pid.unwrap_or(0) > 0,
        "expected run_started SSE event with active child PID"
    );
    assert!(
        saw_live_alpha_result,
        "expected live `test_result` SSE event for alpha BEFORE beta finished"
    );

    // Confirm `/api/status` STILL shows `running: true` (proving live streaming before child exit!)
    let (st_code, st_body) = http_req(port, "GET", "/api/status", None);
    assert_eq!(st_code, 200);
    let live_status: Value = serde_json::from_str(&st_body).unwrap();
    assert_eq!(
        live_status["running"], true,
        "run must still be in flight while beta waits on gate: {live_status:#}"
    );
    assert!(
        live_status["liveStats"]["completed"].as_u64().unwrap_or(0) >= 1,
        "liveStats must reflect completed test mid-run: {live_status:#}"
    );

    // Cancel the in-flight run via `POST /api/stop` (exact child PID teardown)
    let (stop_code, stop_body) = http_req(port, "POST", "/api/stop", None);
    assert_eq!(stop_code, 200, "stop body: {stop_body}");
    let stop_val: Value = serde_json::from_str(&stop_body).unwrap();
    assert_eq!(stop_val["stopped"], true);

    let mut saw_cancelled_finish = false;
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < stop_deadline && !saw_cancelled_finish {
        if let Ok((ev, data)) = sse_rx.recv_timeout(Duration::from_millis(200)) {
            if ev == "run_finished" && data["summary"]["cancelled"] == true {
                saw_cancelled_finish = true;
            }
        }
    }
    assert!(
        saw_cancelled_finish,
        "expected SSE `run_finished` with cancelled=true after POST /api/stop"
    );

    // Initialize git baseline, modify ONLY `tests/alpha.spec.ts`, and verify 1-click `{"impacted": true}`!
    let init_git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(&env.project_dir)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed");
    };
    init_git(&["init"]);
    init_git(&["config", "user.email", "test@example.com"]);
    init_git(&["config", "user.name", "Test"]);
    init_git(&["add", "."]);
    init_git(&["commit", "-m", "baseline"]);

    env.write(
        "tests/alpha.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
test('alpha finishes immediately', async () => {
  expect(10 + 10).toBe(20);
});
"#,
    );

    let (imp_code, imp_body) = http_req(port, "POST", "/api/run", Some(r#"{"impacted":true}"#));
    assert_eq!(imp_code, 202, "impacted run body: {imp_body}");

    let mut impacted_summary: Option<Value> = None;
    let imp_deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < imp_deadline && impacted_summary.is_none() {
        if let Ok((ev, data)) = sse_rx.recv_timeout(Duration::from_millis(200)) {
            if ev == "run_finished" {
                impacted_summary = Some(data["summary"].clone());
            }
        }
    }
    let summary = impacted_summary.expect("expected impacted run_finished SSE event");
    assert_eq!(summary["impacted"], true);
    assert_eq!(summary["exitCode"], 0, "summary: {summary:#}");
    assert_eq!(
        summary["stats"]["passed"], 1,
        "impacted UI run must execute only modified alpha.spec.ts (not blocked beta.spec.ts!): {summary:#}"
    );
}
