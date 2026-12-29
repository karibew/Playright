//! End-to-end integration tests for Mission Control v2 (`playright watch` v1.2.0, #162).
//!
//! Launches a real isolated `playrightd` (`PLAYRIGHT_RUNTIME_DIR` temp dir), a local test
//! HTTP server, and `playright watch --port 0 --no-open`, then exercises:
//! - Strict CSP + `X-Frame-Options: DENY` + zero `innerHTML` on `/`
//! - `401` on missing auth token and `403` on DNS-rebinding `Host: evil.com`
//! - `POST /api/navigate` (`javascript:` / `file:` -> `400`; valid `http://` -> `200`)
//! - `POST /api/press`, `POST /api/pin`, `POST /api/unpin`
//! - `GET /api/console` and `GET /api/network` secret redaction
//! - `POST /api/export-test` valid `@crewkit/playright` spec emission with zero secret leaks

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};

fn start_fixture_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("local addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data);
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                let (status, ctype, body) = match path {
                    "/next" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Next Page</title></head><body><h1>Next Page</h1></body></html>",
                    ),
                    "/api/check" => ("200 OK", "application/json", r#"{"ok":true}"#),
                    _ => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>Mission Control Fixture</title></head>
<body>
  <button id="go">Action</button>
  <script>
    console.error("console leak https://app.test/?token=supersecret123");
    fetch("/api/check?token=supersecret123").catch(() => {});
  </script>
</body>
</html>"#,
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    port
}

struct WatchHarness {
    runtime_dir: PathBuf,
    watch_child: Option<Child>,
}

impl WatchHarness {
    fn new(name: &str) -> Self {
        let runtime_dir =
            std::env::temp_dir().join(format!("pr-watch-v2-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(&runtime_dir).expect("create runtime dir");
        Self {
            runtime_dir,
            watch_child: None,
        }
    }

    fn cli(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED");
        cmd
    }

    fn start_watch(&mut self) -> (u16, String) {
        let mut child = self
            .cli(&["watch", "--port", "0", "--no-open"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn playright watch");

        let stdout = child.stdout.take().expect("watch stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if line.contains("PlayRight Mission Control:") {
                    let _ = tx.send(line);
                    break;
                }
            }
        });

        self.watch_child = Some(child);
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("timed out waiting for PlayRight Mission Control startup URL");
        let url = line
            .split("PlayRight Mission Control:")
            .nth(1)
            .map(str::trim)
            .expect("missing URL in startup line");
        let after_host = url
            .strip_prefix("http://127.0.0.1:")
            .expect("expected loopback URL");
        let (port_str, rest) = after_host.split_once('/').expect("expected / after port");
        let port: u16 = port_str.parse().expect("valid port");
        let token = rest
            .split("token=")
            .nth(1)
            .expect("expected token query param")
            .trim()
            .to_string();
        assert!(!token.is_empty(), "watch auth token must be non-empty");
        (port, token)
    }
}

impl Drop for WatchHarness {
    fn drop(&mut self) {
        if let Some(mut child) = self.watch_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.cli(&["daemon", "stop"]).output();
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

struct HttpResp {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

fn send_http(
    port: u16,
    method: &str,
    target: &str,
    host: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect watch server");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set read timeout");
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write request head");
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).expect("write request body");
    }
    stream.flush().expect("flush request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let raw_str = String::from_utf8_lossy(&raw).to_string();
    let (head_str, body_str) = raw_str.split_once("\r\n\r\n").unwrap_or((&raw_str, ""));
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    HttpResp {
        status,
        headers,
        body: body_str.to_string(),
    }
}

#[test]
fn watch_mission_control_v2_security_takeover_inspector_and_export() {
    let _shared = crate::common::shared_test_guard();
    let fixture_port = start_fixture_server();
    let mut harness = WatchHarness::new("e2e");

    // 1. Open a real session with a secret token in the URL so console/network/export all see it.
    let start_url = format!("http://127.0.0.1:{fixture_port}/?token=supersecret123");
    let open_out = harness
        .cli(&["--session", "mc-test", "open", &start_url])
        .output()
        .expect("run playright open");
    assert!(
        open_out.status.success(),
        "playright open failed: {}\n{}",
        String::from_utf8_lossy(&open_out.stdout),
        String::from_utf8_lossy(&open_out.stderr)
    );

    // 2. Start Mission Control v2 server on ephemeral port.
    let (port, token) = harness.start_watch();
    let host = format!("127.0.0.1:{port}");
    let origin = format!("http://127.0.0.1:{port}");

    // 3. Verify `/?token=...` sets HttpOnly cookie and redirects (302 -> /), and `GET /` with
    //    cookie returns 200 with strict CSP, X-Frame-Options: DENY, and zero innerHTML.
    let login_resp = send_http(port, "GET", &format!("/?token={token}"), &host, &[], None);
    assert_eq!(login_resp.status, 302, "GET /?token=... should 302: {}", login_resp.body);
    let set_cookie = login_resp
        .headers
        .get("set-cookie")
        .expect("missing Set-Cookie on 302");
    assert!(
        set_cookie.contains(&format!("pr_watch_tok={token}")),
        "unexpected Set-Cookie: {set_cookie}"
    );
    let cookie_hdr = format!("pr_watch_tok={token}");
    let root_resp = send_http(port, "GET", "/", &host, &[("Cookie", &cookie_hdr)], None);
    assert_eq!(root_resp.status, 200, "GET / failed: {}", root_resp.body);
    let csp = root_resp
        .headers
        .get("content-security-policy")
        .expect("missing Content-Security-Policy header");
    assert!(csp.contains("frame-ancestors 'none'"), "unexpected CSP: {csp}");
    assert_eq!(
        root_resp.headers.get("x-frame-options").map(String::as_str),
        Some("DENY")
    );
    assert!(!root_resp.body.contains("innerHTML"));
    assert!(!root_resp.body.contains("outerHTML"));
    assert!(!root_resp.body.contains("insertAdjacentHTML"));

    // 4. Missing token -> 401; DNS-rebinding Host -> 403.
    let unauth = send_http(port, "GET", "/api/overview", &host, &[], None);
    assert_eq!(unauth.status, 401, "expected 401 without token: {}", unauth.body);

    let rebind = send_http(
        port,
        "GET",
        "/api/overview",
        &format!("evil.com:{port}"),
        &[("X-PlayRight-Token", &token)],
        None,
    );
    assert_eq!(rebind.status, 403, "expected 403 on evil Host: {}", rebind.body);

    let post_headers = [
        ("X-PlayRight-Token", token.as_str()),
        ("Origin", origin.as_str()),
        ("Content-Type", "application/json"),
    ];

    // 5. GET /api/console & GET /api/network -> 200 and zero secret leaks.
    let console_resp = send_http(
        port,
        "GET",
        "/api/console?id=mc-test",
        &host,
        &[("X-PlayRight-Token", &token)],
        None,
    );
    assert_eq!(console_resp.status, 200, "console failed: {}", console_resp.body);
    assert!(
        !console_resp.body.contains("supersecret123"),
        "secret leaked in /api/console: {}",
        console_resp.body
    );
    let console_json: Value = serde_json::from_str(&console_resp.body).expect("console JSON");
    assert_eq!(console_json["redacted"], true);

    let network_resp = send_http(
        port,
        "GET",
        "/api/network?id=mc-test",
        &host,
        &[("X-PlayRight-Token", &token)],
        None,
    );
    assert_eq!(network_resp.status, 200, "network failed: {}", network_resp.body);
    assert!(
        !network_resp.body.contains("supersecret123"),
        "secret leaked in /api/network: {}",
        network_resp.body
    );
    let network_json: Value = serde_json::from_str(&network_resp.body).expect("network JSON");
    assert_eq!(network_json["redacted"], true);

    // 6. POST /api/navigate rejects unsafe schemes with 400 and succeeds on valid http://.
    let bad_js = json!({ "id": "mc-test", "url": "javascript:alert(1)" }).to_string();
    let nav_js = send_http(port, "POST", "/api/navigate", &host, &post_headers, Some(&bad_js));
    assert_eq!(nav_js.status, 400, "javascript: should return 400: {}", nav_js.body);

    let bad_file = json!({ "id": "mc-test", "url": "file:///etc/passwd" }).to_string();
    let nav_file = send_http(
        port,
        "POST",
        "/api/navigate",
        &host,
        &post_headers,
        Some(&bad_file),
    );
    assert_eq!(nav_file.status, 400, "file:// should return 400: {}", nav_file.body);

    let next_url = format!("http://127.0.0.1:{fixture_port}/next");
    let good_nav = json!({ "id": "mc-test", "url": next_url }).to_string();
    let nav_ok = send_http(
        port,
        "POST",
        "/api/navigate",
        &host,
        &post_headers,
        Some(&good_nav),
    );
    assert_eq!(nav_ok.status, 200, "valid navigate failed: {}", nav_ok.body);

    // 7. POST /api/press, /api/pin, /api/unpin -> 200.
    let press_body = json!({ "id": "mc-test", "key": "Tab" }).to_string();
    let press_resp = send_http(
        port,
        "POST",
        "/api/press",
        &host,
        &post_headers,
        Some(&press_body),
    );
    assert_eq!(press_resp.status, 200, "press failed: {}", press_resp.body);

    let pin_body = json!({ "id": "mc-test" }).to_string();
    let pin_resp = send_http(port, "POST", "/api/pin", &host, &post_headers, Some(&pin_body));
    assert_eq!(pin_resp.status, 200, "pin failed: {}", pin_resp.body);

    let unpin_resp = send_http(
        port,
        "POST",
        "/api/unpin",
        &host,
        &post_headers,
        Some(&pin_body),
    );
    assert_eq!(unpin_resp.status, 200, "unpin failed: {}", unpin_resp.body);

    // 8. POST /api/export-test -> 200 with valid @crewkit/playright spec and zero secret leaks.
    let export_body = json!({ "id": "mc-test", "name": "Mission Control Flow" }).to_string();
    let export_resp = send_http(
        port,
        "POST",
        "/api/export-test",
        &host,
        &post_headers,
        Some(&export_body),
    );
    assert_eq!(export_resp.status, 200, "export-test failed: {}", export_resp.body);
    assert!(
        !export_resp.body.contains("supersecret123"),
        "secret leaked in /api/export-test: {}",
        export_resp.body
    );
    let export_json: Value = serde_json::from_str(&export_resp.body).expect("export JSON");
    assert_eq!(export_json["redacted"], true);
    let spec = export_json["spec"].as_str().expect("spec string");
    assert!(spec.contains("@crewkit/playright"), "spec missing import: {spec}");
    assert!(spec.contains("test("), "spec missing test block: {spec}");
}
