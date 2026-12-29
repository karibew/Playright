//! End-to-end loopback TCP integration tests for remote `playrightd` (#133).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct RemoteFixture {
    root: PathBuf,
    server_rt: PathBuf,
    client_rt: PathBuf,
    daemon: Option<Child>,
    _shared_guard: crate::common::SharedTestGuard,
}

impl RemoteFixture {
    fn new(tag: &str) -> Self {
        let guard = crate::common::shared_test_guard();
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!("/tmp/pr-remote-{tag}-{id:x}"));
        let server_rt = root.join("server-rt");
        let client_rt = root.join("client-rt");
        fs::create_dir_all(&server_rt).unwrap();
        fs::create_dir_all(&client_rt).unwrap();
        Self {
            root,
            server_rt,
            client_rt,
            daemon: None,
            _shared_guard: guard,
        }
    }

    fn bin_cmd(&self, runtime_dir: &PathBuf) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.root)
            .env("PLAYRIGHT_RUNTIME_DIR", runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env_remove("PLAYRIGHT_REMOTE")
            .env_remove("PLAYRIGHT_REMOTE_TOKEN")
            .env_remove("PLAYRIGHT_REMOTE_TOKEN_FILE")
            .env_remove("PLAYRIGHT_DAEMON_LISTEN")
            .env_remove("PLAYRIGHT_DAEMON_TOKEN")
            .env_remove("PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND")
            .stdin(Stdio::null());
        cmd
    }

    fn start_remote_daemon(&mut self) -> (String, PathBuf) {
        let child = self
            .bin_cmd(&self.server_rt)
            .args(["daemon", "run", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.root.join("daemon.stderr")).unwrap())
            .spawn()
            .expect("spawn remote playrightd");
        self.daemon = Some(child);

        let addr_path = self.server_rt.join("remote.addr");
        let token_path = self.server_rt.join("remote.token");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if addr_path.is_file() && token_path.is_file() {
                let addr = fs::read_to_string(&addr_path).unwrap_or_default();
                let addr = addr.trim().to_string();
                let tok = fs::read_to_string(&token_path).unwrap_or_default();
                if !addr.is_empty() && !tok.trim().is_empty() {
                    return (addr, token_path);
                }
            }
            if let Some(status) = self.daemon.as_mut().and_then(|d| d.try_wait().unwrap()) {
                let stderr = fs::read_to_string(self.root.join("daemon.stderr"))
                    .unwrap_or_default();
                panic!("remote playrightd exited early with {status}:\n{stderr}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for remote.addr and remote.token"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for RemoteFixture {
    fn drop(&mut self) {
        if let Some(ref mut d) = self.daemon {
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn non_loopback_bind_requires_allow_remote_bind_and_ssh_rejects_dash_host() {
    let fx = RemoteFixture::new("guards");

    let out = fx
        .bin_cmd(&fx.server_rt)
        .args(["daemon", "run", "--listen", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected 0.0.0.0 bind without opt-in to fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--allow-remote-bind"),
        "expected clear non-loopback error, got: {stderr}"
    );

    let ssh_out = fx
        .bin_cmd(&fx.client_rt)
        .args(["daemon", "connect", "--", "-oProxyCommand=id"])
        .output()
        .unwrap();
    assert!(
        !ssh_out.status.success(),
        "expected dash-prefixed SSH target to be rejected by parse_ssh_destination"
    );
    let ssh_stderr = String::from_utf8_lossy(&ssh_out.stderr);
    assert!(
        ssh_stderr.contains("starting with '-'"),
        "expected parser guard error for dash-prefixed SSH host, got: {ssh_stderr}"
    );
}

#[test]
fn remote_tcp_daemon_auth_cli_sdk_test_and_shutdown() {
    let mut fx = RemoteFixture::new("e2e");
    let (addr, token_path) = fx.start_remote_daemon();
    let remote_url = format!("tcp://{addr}");

    // 1. Verify auto-generated 256-bit hex token file has 0600 permissions.
    let token = fs::read_to_string(&token_path).unwrap();
    let token = token.trim();
    assert_eq!(token.len(), 64, "expected 256-bit hex token");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "remote.token must be owner-only 0600");
    }

    // 2. Verify raw unauthenticated TCP peer sending an RPC frame is rejected immediately.
    {
        let mut raw = TcpStream::connect(&addr).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // Send JSON format byte 'J' + an invalid auth frame (actually a Ping RPC without token).
        let fake_rpc = br#"{"protocol_version":1,"request_id":1,"session_id":"default","command":{"type":"ping"}}"#;
        raw.write_all(b"J").unwrap();
        raw.write_all(&(fake_rpc.len() as u32).to_le_bytes())
            .unwrap();
        raw.write_all(fake_rpc).unwrap();
        raw.flush().unwrap();

        let mut buf = [0u8; 256];
        let n = raw.read(&mut buf).unwrap_or(0);
        assert_eq!(
            n, 0,
            "unauthenticated peer sending RPC instead of AuthHandshake must be closed immediately"
        );
    }

    // 3. Verify CLI with wrong bearer token fails and NEVER spawns a local daemon.
    let bad_auth = fx
        .bin_cmd(&fx.client_rt)
        .env("PLAYRIGHT_REMOTE_TOKEN", "wrong-token")
        .args(["--remote", &remote_url, "status"])
        .output()
        .unwrap();
    assert!(!bad_auth.status.success(), "wrong token must fail");
    let bad_stderr = String::from_utf8_lossy(&bad_auth.stderr);
    assert!(
        bad_stderr.contains("authentication failed"),
        "expected auth failure error, got: {bad_stderr}"
    );
    assert!(
        !fx.client_rt.join("playrightd.sock").exists(),
        "remote mode must never auto-spawn a local daemon"
    );

    // 4. Verify authenticated CLI commands (`status`, `top`, `open`, `eval`) over TCP.
    let status_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "status",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        status_out.status.success(),
        "remote status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["status"], "ok");
    // Bearer token must NEVER appear in status output.
    assert!(!String::from_utf8_lossy(&status_out.stdout).contains(token));

    let top_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "top",
            "--once",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        top_out.status.success(),
        "remote top failed: {}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let top_json: serde_json::Value = serde_json::from_slice(&top_out.stdout).unwrap();
    assert_eq!(top_json["remote"], true);

    let open_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "--session",
            "remote-cli",
            "open",
            "data:text/html,<h1>RemoteOK</h1>",
            "--no-snap",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        open_out.status.success(),
        "remote open failed: {}\ndaemon stderr:\n{}",
        String::from_utf8_lossy(&open_out.stderr),
        fs::read_to_string(fx.root.join("daemon.stderr")).unwrap_or_default()
    );

    let eval_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "--session",
            "remote-cli",
            "eval",
            "document.querySelector('h1').textContent",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        eval_out.status.success(),
        "remote eval failed: {}",
        String::from_utf8_lossy(&eval_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&eval_out.stdout).contains("RemoteOK"),
        "expected RemoteOK in eval output"
    );

    // 5. Verify `@crewkit/playright` SDK `playright test` against the remote TCP daemon.
    fs::create_dir_all(fx.root.join("tests")).unwrap();
    fs::write(
        fx.root.join("tests/remote.spec.ts"),
        r#"import { test, expect } from '@crewkit/playright';

test('runs against remote tcp daemon', async ({ page }) => {
  await page.goto('data:text/html,<div id="msg">hello remote</div>');
  await expect(page.locator('#msg')).toHaveText('hello remote');
});
"#,
    )
    .unwrap();

    let test_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "test",
            "--workers=1",
        ])
        .output()
        .unwrap();
    assert!(
        test_out.status.success(),
        "remote `playright test` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    assert!(
        !fx.client_rt.join("playrightd.sock").exists(),
        "remote `playright test` must never auto-spawn a local daemon"
    );

    // 6. Cleanly stop the remote daemon over TCP.
    let stop_out = fx
        .bin_cmd(&fx.client_rt)
        .args([
            "--remote",
            &remote_url,
            "--remote-token-file",
            token_path.to_str().unwrap(),
            "daemon",
            "stop",
        ])
        .output()
        .unwrap();
    assert!(
        stop_out.status.success(),
        "remote daemon stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );

    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let mut exited = false;
    while Instant::now() < exit_deadline {
        if fx
            .daemon
            .as_mut()
            .is_some_and(|d| d.try_wait().unwrap().is_some())
        {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(exited, "remote playrightd did not exit after remote `daemon stop`");
}
