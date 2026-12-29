//! #96: a managed web server lives with the daemon across overlapping and successive runs.
use std::fs;
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static WS_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Env(PathBuf, #[allow(dead_code)] crate::common::SharedTestGuard);

impl Env {
    fn new(idle_secs: u64, base_path: &str) -> Self {
        let guard = crate::common::shared_test_guard();
        let seq = WS_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/pr-ws-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("rt")).unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        fs::write(
            root.join("rt/config.toml"),
            format!("[daemon]\nweb_server_idle_secs = {idle_secs}\n"),
        )
        .unwrap();
        fs::write(
            root.join("server.cjs"),
            r#"const fs = require('node:fs');
const server = require('node:http').createServer((req, res) => {
  if (req.url !== '/ready') res.statusCode = 404;
  res.end(JSON.stringify([process.pid, server.address().port, process.env.SERVER_TAG]));
});
server.listen(Number(process.env.PORT), '127.0.0.1', () => {
  fs.appendFileSync('starts', process.pid + '\n');
});
// If a regression leaves a server alive after the test fixture is gone, exit on our own.
setInterval(() => { if (!fs.existsSync('server.cjs')) process.exit(1); }, 500).unref();
"#,
        )
        .unwrap();
        let use_config = if base_path.is_empty() {
            String::new()
        } else {
            format!("use: {{ baseURL: 'http://127.0.0.1:0{base_path}' }},")
        };
        fs::write(
            root.join("playright.config.ts"),
            format!(
                r#"export default {{
  globalSetup: './setup.ts',
  {use_config}
  webServer: {{
    command: 'node server.cjs',
    url: 'http://127.0.0.1:0/ready',
    env: {{ SERVER_TAG: 'managed' }},
    reuseExistingServer: true,
    timeout: 10000,
  }},
}};
"#
            ),
        )
        .unwrap();
        fs::write(
            root.join("setup.ts"),
            r#"import assert from 'node:assert/strict';
import fs from 'node:fs';
export default async function setup(config) {
  const base = new URL(config.use.baseURL);
  const [pid, port, tag] = await (await fetch(new URL('/ready', base))).json();
  assert.equal(tag, 'managed');
  assert.equal(base.origin, 'http://127.0.0.1:' + port);
  assert.equal(process.env.PORT, String(port));
  assert.equal(base.pathname, 'EXPECTED_PATH');
  process.env.SETUP_SERVER = String(pid);
  const runner = process.ppid;
  fs.writeFileSync('setup-' + runner, String(process.pid));
  fs.writeFileSync('ready-' + runner, JSON.stringify([pid, port]));
  for (;;) {
    // Bun caches process.ppid. Probe the original runner before writing the ready
    // marker to its pipe, even when the hold file has just been removed.
    try { process.kill(runner, 0); } catch (err) {
      if (err.code === 'ESRCH') process.exit(0);
      throw err;
    }
    if (!fs.existsSync('hold')) break;
    await new Promise(resolve => setTimeout(resolve, 40));
  }
}
"#
            .replace(
                "EXPECTED_PATH",
                if base_path.is_empty() { "/" } else { base_path },
            ),
        )
        .unwrap();
        fs::write(
            root.join("tests/server.spec.ts"),
            r#"import { test, expect } from '@crewkit/playright';
import { writeFileSync } from 'node:fs';
test('the surviving worker still sees the leased server', async ({ baseURL }) => {
  expect(baseURL).toBe('http://127.0.0.1:' + process.env.PORT + '/app/');
  const [pid] = await (await fetch(new URL('/ready', baseURL))).json();
  expect(String(pid)).toBe(process.env.SETUP_SERVER);
  writeFileSync('worker-ok', 'ok');
});
"#,
        )
        .unwrap();
        Self(root, guard)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.0.join("rt"))
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env("PLAYRIGHT_SWEEP_INTERVAL_MS", "50")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env_remove("PORT")
            .env_remove("SERVER_TAG")
            .env_remove("PLAYRIGHT_HEADED")
            .stdin(Stdio::null());
        cmd
    }

    fn start(&self, setup_only: bool) -> (Runner, (u32, u16)) {
        self.start_with(self.command(), setup_only)
    }

    fn start_with(&self, mut cmd: Command, setup_only: bool) -> (Runner, (u32, u16)) {
        cmd.args(["test", "--workers=1"]);
        if setup_only {
            // Run globalSetup and filter out the browser test.
            cmd.args(["--grep", "no such test"]);
        }
        let mut runner = Runner(cmd.spawn().unwrap());
        let ready = self.0.join(format!("ready-{}", runner.0.id()));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = runner.0.try_wait().unwrap();
            if let Some(server) = fs::read(&ready)
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
            {
                return (runner, server);
            }
            assert!(status.is_none(), "runner exited before setup: {status:?}");
            assert!(
                Instant::now() < deadline,
                "setup never contacted the server"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    fn probe(&self) -> (u32, u16) {
        let (runner, server) = self.start(true);
        runner.finish();
        server
    }
}

struct Runner(Child);

impl Runner {
    fn finish(mut self) {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "runner failed: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "runner never exited");
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if self.0.join("rt/playrightd.sock").exists() || self.0.join("rt/playrightd.pid").exists() {
            let _ = self.command().args(["daemon", "stop"]).output();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

const WAITING: &str = "waiting for a webServer slot";

/// A setup-only run whose stderr goes to `<dir>/<name>`.
fn spawn_waiting(mut cmd: Command, dir: &std::path::Path, name: &str) -> Runner {
    cmd.current_dir(dir)
        .args(["test", "--workers=1", "--grep", "no such test"])
        .stderr(fs::File::create(dir.join(name)).unwrap());
    Runner(cmd.spawn().unwrap())
}

fn wait_for_text(path: &std::path::Path, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fs::read_to_string(path).is_ok_and(|s| s.contains(text)) {
        assert!(
            Instant::now() < deadline,
            "{text:?} never appeared in {}: {:?}",
            path.display(),
            fs::read_to_string(path)
        );
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn wait_for_shutdown(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
        assert!(Instant::now() < deadline, "port {port} still listening");
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[test]
fn killing_the_first_runner_keeps_the_second_lease_until_release_then_idle() {
    let env = Env::new(1, "/app/");
    fs::write(env.0.join("hold"), "").unwrap();
    let (mut first, server) = env.start(false);
    let (second, shared) = env.start(false);
    assert_eq!(server, shared);
    let snapshot = env.command().args(["top", "--json"]).output().unwrap();
    assert!(snapshot.status.success());
    let view: serde_json::Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    let rows = view["processes"].as_array().unwrap();
    assert!(!rows.iter().any(|row| row["kind"] == "worker"));
    for runner in [first.0.id(), second.0.id()] {
        let setup: u32 = fs::read_to_string(env.0.join(format!("setup-{runner}")))
            .unwrap()
            .parse()
            .unwrap();
        assert!(rows.iter().any(|row| row["pid"] == setup
            && row["kind"] == "runner-helper"
            && row["run_pid"] == runner));
    }
    assert_eq!(view["servers"][0]["leases"], 2);
    assert_eq!(view["servers"][0]["port"], server.1);
    assert!(view["processes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["pid"] == server.0 && p["kind"] == "web-server" && p["run_pid"].is_null()));
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    // Hold the second lease past the idle limit (1s + 50ms sweep) before the worker checks the same PID.
    std::thread::sleep(Duration::from_millis(1150));
    fs::remove_file(env.0.join("hold")).unwrap();
    second.finish();
    assert!(env.0.join("worker-ok").exists());
    assert_eq!(
        fs::read_to_string(env.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    wait_for_shutdown(server.1);
}

#[test]
fn sequential_runs_reuse_the_server_and_daemon_sigkill_reaps_it() {
    let env = Env::new(60, "");
    let mut agent = env.command();
    agent
        .env("AGENT_INDEX", "1")
        .env("PLAYRIGHT_SESSION", "agent-a")
        .env("CLAUDE_SESSION_ID", "claude-1")
        .env("CODEX_THREAD_ID", "codex-1");
    let (runner, server) = env.start_with(agent, true);
    runner.finish();
    let mut second_agent = env.command();
    second_agent
        .env("AGENT_INDEX", "2")
        .env("PLAYRIGHT_SESSION", "agent-b")
        .env("CLAUDE_SESSION_ID", "claude-2")
        .env("CODEX_THREAD_ID", "codex-2");
    let (runner2, server2) = env.start_with(second_agent, true);
    runner2.finish();
    assert_eq!(server2, server);
    assert_eq!(env.probe(), server);
    let pid: i32 = fs::read_to_string(env.0.join("rt/playrightd.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    wait_for_shutdown(server.1);
    let restarted = env.probe();
    assert_ne!(restarted.0, server.0);
    assert_eq!(
        fs::read_to_string(env.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn worktrees_and_environment_are_isolated_and_only_idle_servers_are_evicted() {
    let a = Env::new(60, "");
    let b = Env::new(60, "");
    fs::write(a.0.join("hold"), "").unwrap();
    fs::write(b.0.join("hold"), "").unwrap();
    let (first, original) = a.start(true);
    let mut other_tree = a.command();
    other_tree.current_dir(&b.0);
    let (second, other) = b.start_with(other_tree, true);
    assert_ne!(original.0, other.0);
    assert_ne!(original.1, other.1);

    // The pool is full of leased servers: a third distinct server waits instead of failing.
    let mut different = a.command();
    different.env("SERVER_MODE", "different");
    let waiting = spawn_waiting(different, &a.0, "stderr-different");
    wait_for_text(&a.0.join("stderr-different"), WAITING);
    drop(waiting);

    fs::remove_file(b.0.join("hold")).unwrap();
    second.finish();
    let mut changed = a.command();
    changed.env("SERVER_MODE", "different");
    let (third, replaced) = a.start_with(changed, true);
    assert_ne!(replaced.0, original.0);
    assert_ne!(replaced.0, other.0);
    wait_for_shutdown(other.1);
    fs::remove_file(a.0.join("hold")).unwrap();
    first.finish();
    third.finish();
    assert_eq!(a.probe(), original);
}

#[test]
fn startup_failure_releases_capacity_and_never_adopts_an_external_server() {
    let env = Env::new(60, "");
    let config = env.0.join("playright.config.ts");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        env.0.join("rt/config.toml"),
        "[daemon]\nmax_web_servers = 1\n",
    )
    .unwrap();
    for (command, expected) in [
        ("exit 17", "exited before it was ready"),
        ("sleep 30", "did not become reachable"),
    ] {
        fs::write(
            &config,
            original
                .replace("node server.cjs", command)
                .replace("10000", "500"),
        )
        .unwrap();
        let out = env.command().arg("test").output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
    fs::write(&config, original).unwrap();
    let managed = env.probe();

    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    // First HTTP response is a 503, then a successful response. A plain TCP
    // connection (including the occupancy probe) cannot establish readiness.
    let replies = std::thread::spawn(move || {
        use std::io::{Read, Write};
        for status in ["503 Busy", "200 OK"] {
            loop {
                let (mut socket, _) = listener.accept().unwrap();
                if socket.read(&mut [0; 256]).unwrap_or(0) != 0 {
                    write!(socket, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").unwrap();
                    break;
                }
            }
        }
        listener
    });
    for reuse in [false, true] {
        fs::write(
            &config,
            format!(
                r#"export default {{
  webServer: {{ command: 'exit 1', url: 'http://127.0.0.1:{port}', timeout: 2000, reuseExistingServer: {reuse} }}
}}"#
            ),
        )
        .unwrap();
        let out = env
            .command()
            .args(["test", "--grep", "no such test"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            reuse,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !reuse {
            assert!(String::from_utf8_lossy(&out.stderr).contains("already in use"));
        }
    }
    assert!(env
        .command()
        .args(["daemon", "stop"])
        .output()
        .unwrap()
        .status
        .success());
    wait_for_shutdown(managed.1);
    assert!(replies.is_finished(), "runner accepted a 503");
    let listener = replies.join().unwrap();
    assert!(TcpStream::connect(listener.local_addr().unwrap()).is_ok());
}

#[test]
fn server_array_resolves_each_url_and_preserves_explicit_base_url() {
    let env = Env::new(60, "");
    fs::write(
        env.0.join("playright.config.ts"),
        r#"
export default {
  globalSetup: './setup.ts',
  use: { baseURL: 'https://example.invalid/' },
  webServer: ['api', 'app'].map(tag => ({
    command: 'node server.cjs', url: 'http://127.0.0.1:0/ready',
    env: { SERVER_TAG: tag }, timeout: 10000,
  })),
};
"#,
    )
    .unwrap();
    fs::write(
        env.0.join("setup.ts"),
        r#"
import assert from 'node:assert/strict';
export default async function setup(config) {
  assert.equal(config.use.baseURL, 'https://example.invalid/');
  assert.equal(process.env.PORT, undefined);
  const [api, app] = await Promise.all(config.webServer.map(async ({ url }) => {
    assert.equal(new URL(url).pathname, '/ready');
    return (await fetch(url)).json();
  }));
  assert.notEqual(api[1], app[1]);
  assert.deepEqual([api[2], app[2]], ['api', 'app']);
}
"#,
    )
    .unwrap();
    assert!(env
        .command()
        .args(["test", "--grep", "no such test"])
        .status()
        .unwrap()
        .success());
}

#[test]
fn retries_when_another_listener_takes_the_allocated_port() {
    let env = Env::new(60, "");
    let script = env.0.join("server.cjs");
    let original = fs::read_to_string(&script).unwrap();
    fs::write(
        &script,
        format!(
            r#"
const io = require('node:fs');
if (!io.existsSync('requested')) {{
  io.writeFileSync('requested', process.env.PORT);
  setInterval(() => {{ if (io.existsSync('taken')) process.exit(1); }}, 10);
}} else {{
{original}
}}
"#
        ),
    )
    .unwrap();
    let dir = env.0.clone();
    let rival = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(port) = fs::read_to_string(dir.join("requested"))
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            {
                let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
                fs::write(dir.join("taken"), "").unwrap();
                return socket;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let server = env.probe();
    assert_ne!(server.1, rival.join().unwrap().local_addr().unwrap().port());
}

fn single_slot(env: &Env) {
    fs::write(
        env.0.join("rt/config.toml"),
        "[daemon]\nmax_web_servers = 1\nweb_server_idle_secs = 60\n",
    )
    .unwrap();
}

#[test]
fn a_full_pool_queues_the_next_run_until_a_slot_frees() {
    let a = Env::new(60, "");
    let b = Env::new(60, "");
    single_slot(&a);
    fs::write(a.0.join("hold"), "").unwrap();
    let (first, held) = a.start(true);

    // Another worktree, same daemon: needs its own server, so it must wait.
    let second = spawn_waiting(a.command(), &b.0, "stderr");
    wait_for_text(&b.0.join("stderr"), WAITING);
    assert!(!b.0.join(format!("ready-{}", second.0.id())).exists());

    fs::remove_file(a.0.join("hold")).unwrap();
    first.finish();
    second.finish();
    let stderr = fs::read_to_string(b.0.join("stderr")).unwrap();
    assert!(!stderr.contains("slots are busy"), "{stderr}");
    // The first run's idle server was evicted to make room.
    wait_for_shutdown(held.1);
}

#[test]
fn a_killed_waiting_run_leaves_the_queue() {
    let a = Env::new(60, "");
    let b = Env::new(60, "");
    let c = Env::new(60, "");
    single_slot(&a);
    fs::write(a.0.join("hold"), "").unwrap();
    let (first, _) = a.start(true);
    let mut second = spawn_waiting(a.command(), &b.0, "stderr");
    wait_for_text(&b.0.join("stderr"), WAITING);
    let third = spawn_waiting(a.command(), &c.0, "stderr");
    wait_for_text(&c.0.join("stderr"), WAITING);
    // `second` is at the head. Killing it must hand its place to `third`.
    second.0.kill().unwrap();
    second.0.wait().unwrap();
    fs::remove_file(a.0.join("hold")).unwrap();
    first.finish();
    third.finish();
    // The killed run never got a slot, so its server never started.
    assert!(!b.0.join("starts").exists());
}

#[test]
fn global_timeout_ends_a_queued_wait() {
    let a = Env::new(60, "");
    let b = Env::new(60, "");
    single_slot(&a);
    fs::write(a.0.join("hold"), "").unwrap();
    let (first, _) = a.start(true);
    let mut cmd = a.command();
    cmd.current_dir(&b.0)
        .args(["test", "--workers=1", "--grep", "no such test", "--global-timeout=1500"])
        .stderr(fs::File::create(b.0.join("stderr")).unwrap());
    let started = Instant::now();
    let mut waiting = Runner(cmd.spawn().unwrap());
    let deadline = started + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = waiting.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the wait ignored --global-timeout");
        std::thread::sleep(Duration::from_millis(40));
    };
    assert!(!status.success());
    let stderr = fs::read_to_string(b.0.join("stderr")).unwrap();
    assert!(stderr.contains(WAITING), "{stderr}");
    assert!(stderr.contains("global timeout reached while waiting"), "{stderr}");
    fs::remove_file(a.0.join("hold")).unwrap();
    first.finish();
}

#[test]
fn a_run_cannot_wait_for_a_slot_it_holds_itself() {
    let env = Env::new(60, "");
    single_slot(&env);
    fs::write(
        env.0.join("playright.config.ts"),
        r#"export default {
  webServer: ['api', 'app'].map(tag => ({
    command: 'node server.cjs', url: 'http://127.0.0.1:0/ready',
    env: { SERVER_TAG: tag }, timeout: 10000,
  })),
};
"#,
    )
    .unwrap();
    let out = env
        .command()
        .args(["test", "--grep", "no such test"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("can never get another"));
}

#[test]
fn a_server_inherits_the_users_umask_not_the_daemons() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let env = Env::new(60, "");
    fs::write(
        env.0.join("server.cjs"),
        fs::read_to_string(env.0.join("server.cjs")).unwrap()
            + "require('node:fs').writeFileSync('made-by-server', '');\n",
    )
    .unwrap();
    let mut cmd = env.command();
    unsafe {
        cmd.pre_exec(|| {
            libc::umask(0o027);
            Ok(())
        });
    }
    let (runner, _) = env.start_with(cmd, true);
    runner.finish();
    let mode = fs::metadata(env.0.join("made-by-server"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o640);
}
