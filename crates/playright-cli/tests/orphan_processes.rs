//! #92: nothing PlayRight starts outlives its owner, even when the owner is killed with
//! SIGKILL (an agent session closed, `kill -9`), which no cleanup code in the owner survives.
//!
//! - A killed `playright test`: its `webServer`, its `globalSetup` process and what that
//!   started, and its test workers.
//! - A killed daemon: its Chromium (and the WebKit helper on macOS).
//!
//! Every test polls with deadlines and, whatever happens, kills the processes it recorded by
//! exact PID, so a failing run leaves nothing behind.

use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Env {
    base: PathBuf,
    runtime_dir: PathBuf,
    project_dir: PathBuf,
    /// PIDs to kill (SIGKILL, exact PID) when the test ends, whatever its outcome.
    recorded: Vec<i32>,
}

impl Env {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-orphan-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self { base, runtime_dir, project_dir, recorded: Vec::new() }
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID");
        cmd
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.command(args).output().expect("run playright");
        assert!(
            out.status.success(),
            "playright {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.project_dir.join(name)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for &pid in &self.recorded {
            if alive(pid) {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        let _ = self.command(&["daemon", "stop"]).output();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// True while `pid` exists and is not a zombie of ours (callers reap their own children).
fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

fn wait_for_pid_file(path: &Path, deadline: Instant, what: &str) -> i32 {
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(pid) = s.trim().parse::<i32>() {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "{what} never wrote {}", path.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The processes of `pids` still alive once `within` has passed (or as soon as none is).
fn survivors(pids: &[(&str, i32)], within: Duration) -> Vec<String> {
    let deadline = Instant::now() + within;
    loop {
        let left: Vec<String> = pids
            .iter()
            .filter(|(_, pid)| alive(*pid))
            .map(|(name, pid)| format!("{name} (pid {pid})"))
            .collect();
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sigkill_and_reap(child: &mut Child) {
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    let _ = child.wait();
}

fn write_server(env: &Env, port: u16) {
    std::fs::write(
        env.file("server.cjs"),
        format!(
            r#"const http = require('node:http');
require('node:fs').writeFileSync({pid_file:?}, String(process.pid));
http.createServer((req, res) => {{
  res.writeHead(200, {{ 'content-type': 'text/html' }});
  res.end('<!doctype html><h1 id="ws">served</h1>');
}}).listen({port}, '127.0.0.1');
"#,
            pid_file = env.file("server.pid").to_string_lossy()
        ),
    )
    .unwrap();
}

/// A run with a `webServer`, a `globalSetup` that starts a background child, and a test that
/// hangs: the runner is killed while all of them are alive.
#[test]
fn a_killed_runner_leaves_no_web_server_setup_or_worker_behind() {
    let mut env = Env::new("runner");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    write_server(&env, port);
    std::fs::write(
        env.file("global-setup.ts"),
        format!(
            r#"import {{ spawn }} from 'node:child_process';
import {{ writeFileSync }} from 'node:fs';

export default async function globalSetup() {{
  writeFileSync({setup_pid:?}, String(process.pid));
  const child = spawn(process.execPath, ['-e', 'setInterval(() => {{}}, 1000)'], {{ stdio: 'ignore' }});
  writeFileSync({child_pid:?}, String(child.pid));
  child.unref();
}}
"#,
            setup_pid = env.file("setup.pid").to_string_lossy(),
            child_pid = env.file("setup-child.pid").to_string_lossy()
        ),
    )
    .unwrap();
    std::fs::write(
        env.file("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 1,
  timeout: 120000,
  globalSetup: './global-setup.ts',
  use: {{ baseURL: 'http://127.0.0.1:{port}', engine: 'chromium' }},
  webServer: {{
    command: 'sh -c "node server.cjs"',
    url: 'http://127.0.0.1:{port}/',
    reuseExistingServer: false,
    timeout: 15000,
  }},
}});
"#
        ),
    )
    .unwrap();
    std::fs::write(
        env.file("tests/hang.spec.ts"),
        format!(
            r#"import {{ test }} from '@playright/test';
import {{ writeFileSync }} from 'node:fs';

test('hangs until the runner is killed', async () => {{
  writeFileSync({worker_pid:?}, String(process.pid));
  await new Promise((resolve) => setTimeout(resolve, 110000));
}});
"#,
            worker_pid = env.file("worker.pid").to_string_lossy()
        ),
    )
    .unwrap();

    let mut runner = env
        .command(&["test", "--workers", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start playright test");
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut pids = Vec::new();
    for (name, file) in [
        ("webServer", "server.pid"),
        ("globalSetup", "setup.pid"),
        ("globalSetup's child", "setup-child.pid"),
        ("test worker", "worker.pid"),
    ] {
        let pid = wait_for_pid_file(&env.file(file), deadline, name);
        env.recorded.push(pid);
        pids.push((name, pid));
    }

    sigkill_and_reap(&mut runner);
    let left = survivors(&pids, Duration::from_secs(10));
    assert!(left.is_empty(), "still running 10 s after the runner was killed: {left:?}");
}

/// The daemon is killed while its engines are running.
#[test]
fn a_killed_daemon_leaves_no_browser_behind() {
    let mut env = Env::new("daemon");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n<h1>hi</h1>",
            );
        }
    });
    let url = format!("http://127.0.0.1:{port}/");
    env.run_ok(&["--session", "chr", "open", &url, "--no-snap"]);
    if cfg!(target_os = "macos") {
        env.run_ok(&["--session", "wk", "--engine", "webkit", "open", &url, "--no-snap"]);
    }
    let status: Value = serde_json::from_str(&env.run_ok(&["status", "--json"])).unwrap();
    let payload = &status["data"]["payload"];
    let daemon_pid = payload["daemon_pid"].as_i64().expect("daemon_pid") as i32;
    let mut pids = vec![(
        "Chromium",
        payload["chromium_pid"].as_i64().expect("chromium_pid") as i32,
    )];
    if cfg!(target_os = "macos") {
        pids.push(("WebKit helper", payload["webkit_pid"].as_i64().expect("webkit_pid") as i32));
    }
    env.recorded.extend(pids.iter().map(|(_, pid)| *pid));

    // The daemon is not our child: no zombie to reap, it is gone once kill(0) fails.
    unsafe {
        libc::kill(daemon_pid, libc::SIGKILL);
    }
    let left = survivors(&pids, Duration::from_secs(10));
    assert!(left.is_empty(), "still running 10 s after the daemon was killed: {left:?}");
}
