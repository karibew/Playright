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
    /// Process groups to kill the same way (the web server's `sh` wrappers).
    groups: Vec<i32>,
    _shared_guard: crate::common::SharedTestGuard,
}

impl Env {
    fn new(name: &str) -> Self {
        let guard = crate::common::shared_test_guard();
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-orphan-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self { base, runtime_dir, project_dir, recorded: Vec::new(), groups: Vec::new(), _shared_guard: guard }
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

    /// Records `pid` for cleanup, and its process group if that is not ours.
    fn record(&mut self, pid: i32) {
        self.recorded.push(pid);
        let pgid = unsafe { libc::getpgid(pid) };
        if pgid > 1 && pgid != unsafe { libc::getpgid(0) } && !self.groups.contains(&pgid) {
            self.groups.push(pgid);
        }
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
        for &pgid in &self.groups {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.command(&["daemon", "stop"]).output();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// True while `pid` exists and is not a zombie: an exited process its adopter has not reaped
/// yet is gone for this test's purpose.
fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0 && !is_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.trim_start().starts_with('Z')))
        .unwrap_or(false)
}

/// A copy of the reaper's check (`src/reaper.rs`, `is_zombie`): a test cannot import from the
/// binary crate. Keep the two in step.
#[cfg(target_os = "macos")]
fn is_zombie(pid: i32) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    unsafe {
        *libc::__error() = 0;
    }
    let n = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size)
    };
    n <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Every descendant of `root`, from one `ps` snapshot.
fn descendants(root: i32) -> Vec<i32> {
    let out = StdCommand::new("ps").args(["-A", "-o", "pid=,ppid="]).output().expect("ps");
    let pairs: Vec<(i32, i32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(|n| n.parse::<i32>().ok());
            Some((it.next()??, it.next()??))
        })
        .collect();
    let mut found = vec![root];
    let mut i = 0;
    while i < found.len() {
        let parent = found[i];
        found.extend(pairs.iter().filter(|(_, ppid)| *ppid == parent).map(|(pid, _)| *pid));
        i += 1;
    }
    found.remove(0);
    found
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
    killed_runner_leaves_nothing("runner", "sh -c \"node server.cjs\"", false);
}

/// Some tools (npm's `tree-kill`, agent harnesses) kill a process and all its descendants by
/// parent pid, at once. A web server that left that tree (double fork) must still go.
#[test]
fn a_runner_killed_with_its_whole_process_tree_leaves_no_escaped_web_server() {
    killed_runner_leaves_nothing("tree", "sh -c '(node server.cjs &) ; exec sleep 1000'", true);
}

fn killed_runner_leaves_nothing(name: &str, web_server_command: &str, kill_tree: bool) {
    let mut env = Env::new(name);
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
    command: {web_server_command:?},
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
        env.record(pid);
        pids.push((name, pid));
    }

    if kill_tree {
        let tree = descendants(runner.id() as i32);
        for &pid in &tree {
            env.record(pid);
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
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
    for &(_, pid) in &pids {
        env.recorded.push(pid);
    }

    // The daemon is not our child: no zombie to reap, it is gone once kill(0) fails.
    unsafe {
        libc::kill(daemon_pid, libc::SIGKILL);
    }
    let left = survivors(&pids, Duration::from_secs(10));
    assert!(left.is_empty(), "still running 10 s after the daemon was killed: {left:?}");
}
