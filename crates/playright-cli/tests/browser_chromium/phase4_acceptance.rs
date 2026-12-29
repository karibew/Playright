use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Phase4Env {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
    shared_daemon: bool,
    _shared_guard: crate::common::SharedTestGuard,
}

impl Phase4Env {
    fn new(name: &str) -> Self {
        let guard = crate::common::shared_test_guard();
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "pr-p4-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir,
            project_dir,
            shared_daemon: false,
            _shared_guard: guard,
        }
    }

    #[cfg(unix)]
    fn with_shared_daemon(name: &str) -> Self {
        let (runtime_dir, guard) = crate::common::acquire_shared_daemon_runtime_dir();
        let project_dir = crate::common::unique_temp_dir("pr-p4", name);
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir,
            project_dir,
            shared_daemon: true,
            _shared_guard: guard,
        }
    }

    #[cfg(not(unix))]
    fn with_shared_daemon(name: &str) -> Self {
        Self::new(name)
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_playright")
    }

    fn run_in_dir(&self, dir: &Path, args: &[&str]) -> Output {
        StdCommand::new(Self::bin())
            .args(args)
            .current_dir(dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .output()
            .expect("failed to execute playright")
    }

    fn run_in_project(&self, args: &[&str]) -> Output {
        self.run_in_dir(&self.project_dir, args)
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run_in_project(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "playright {:?} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
            args
        );
        stdout
    }
}

impl Drop for Phase4Env {
    fn drop(&mut self) {
        if self.shared_daemon {
            let _ = std::fs::remove_dir_all(&self.project_dir);
        } else {
            if self.runtime_dir.join("playrightd.sock").exists()
                || self.runtime_dir.join("playrightd.pid").exists()
            {
                let _ = self.run_in_project(&["daemon", "stop"]);
            }
            if let Some(parent) = self.runtime_dir.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    }
}

use crate::common::{headed_test_guard, ChildGuard};

fn find_free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

async fn write_http(
    socket: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    let mut hdrs = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        hdrs.push_str(&format!("{k}: {v}\r\n"));
    }
    hdrs.push_str("\r\n");
    let _ = socket.write_all(hdrs.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
}

async fn start_phase4_server(rec_ready: Arc<AtomicBool>) -> (String, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let _ = tx.send(format!("http://{addr}"));
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let ready_flag = Arc::clone(&rec_ready);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let raw_path = parts.next().unwrap_or("/");
                    let path = raw_path.split('?').next().unwrap_or("/");
                    let cookie_hdr = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                        .map(|l| l.split_once(':').map(|x| x.1.trim()).unwrap_or(""))
                        .unwrap_or("")
                        .to_string();

                    match (method, path) {
                        ("GET", "/app") => {
                            let body = r#"<!doctype html><html><head><title>Mission App</title></head>
<body style="font-family:sans-serif;padding:24px;margin:0;">
  <h1 id="hdr">Mission App</h1>
  <button id="ping-btn" style="padding:12px 24px;font-size:16px;" onclick="document.getElementById('out').textContent='clicked'">Ping Canvas</button>
  <div id="out">idle</div>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/login") => {
                            let body = r#"<!doctype html><html><body>
<h1>Simulated OAuth Login</h1>
<script>
  localStorage.setItem('vip_role', 'owner');
  setTimeout(() => { window.location.href = '/welcome?ok=1'; }, 200);
</script></body></html>"#;
                            write_http(
                                &mut socket,
                                "200 OK",
                                "text/html",
                                &[("Set-Cookie", "pr_vip=oauth-ok; Path=/; HttpOnly")],
                                body,
                            )
                            .await;
                        }
                        ("GET", "/login-trap") => {
                            let body = r#"<!doctype html><html><body>
<h1>Trap Login Redirect</h1>
<script>
  setTimeout(() => { window.location.href = '/welcome-final'; }, 250);
</script></body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/welcome-final") => {
                            write_http(
                                &mut socket,
                                "200 OK",
                                "text/html",
                                &[("Set-Cookie", "pr_trap=passed; Path=/; HttpOnly")],
                                "<!doctype html><html><body><h1>Final Welcome</h1></body></html>",
                            )
                            .await;
                        }
                        ("GET", "/welcome") => {
                            write_http(
                                &mut socket,
                                "200 OK",
                                "text/html",
                                &[],
                                "<!doctype html><html><body><h1 id='w'>Welcome VIP</h1></body></html>",
                            )
                            .await;
                        }
                        ("GET", "/dashboard") => {
                            let body = format!(
                                "<!doctype html><html><body><div id='vip-ck'>{cookie_hdr}</div></body></html>"
                            );
                            write_http(&mut socket, "200 OK", "text/html", &[], &body).await;
                        }
                        ("GET", "/rec") => {
                            let body = r#"<!doctype html><html><body>
  <h1>Recorder Playground</h1>
  <label for="rec-email">Email</label>
  <input id="rec-email" type="text" />
  <button id="rec-submit">Continue</button>
  <script>
    setTimeout(() => {
      const inp = document.getElementById('rec-email');
      inp.value = 'demo@playright.dev';
      inp.dispatchEvent(new Event('change', { bubbles: true }));
      document.getElementById('rec-submit').click();
      fetch('/rec-ready', { method: 'POST' });
    }, 250);
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/rec-unblurred") => {
                            let body = r#"<!doctype html><html><body>
  <h1>Dynamic Unblurred Recorder</h1>
  <input id=":r1:" type="text" placeholder="Project name" />
  <button id="rec2-go">Save</button>
  <script>
    setTimeout(() => {
      const inp = document.getElementById(':r1:');
      inp.value = 'PlayRight Beton';
      inp.dispatchEvent(new Event('input', { bubbles: true }));
      document.getElementById('rec2-go').click();
      fetch('/rec-ready', { method: 'POST' });
    }, 250);
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("POST", "/rec-ready") => {
                            ready_flag.store(true, Ordering::Release);
                            write_http(&mut socket, "200 OK", "text/plain", &[], "ok").await;
                        }
                        _ => {
                            write_http(&mut socket, "404 Not Found", "text/plain", &[], "404")
                                .await;
                        }
                    }
                });
            }
        });
    });
    let base_url = rx.recv().expect("server addr");
    (base_url, handle)
}

async fn http_req(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    json_body: Option<&Value>,
) -> (u16, String, Vec<u8>) {
    http_req_raw(
        port,
        method,
        path,
        token,
        None,
        None,
        json_body.is_some().then_some("application/json"),
        None,
        json_body.map(|v| serde_json::to_vec(v).unwrap()),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn http_req_raw(
    port: u16,
    method: &str,
    path: &str,
    token_hdr: Option<&str>,
    cookie_hdr: Option<&str>,
    origin_hdr: Option<&str>,
    content_type: Option<&str>,
    declared_len: Option<usize>,
    body_bytes_opt: Option<Vec<u8>>,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let body_bytes = body_bytes_opt.unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(tok) = token_hdr {
        req.push_str(&format!("X-PlayRight-Token: {tok}\r\n"));
    }
    if let Some(ck) = cookie_hdr {
        req.push_str(&format!("Cookie: {ck}\r\n"));
    }
    if let Some(orig) = origin_hdr {
        req.push_str(&format!("Origin: {orig}\r\n"));
    }
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(len) = declared_len {
        req.push_str(&format!("Content-Length: {len}\r\n"));
    } else if !body_bytes.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).await.unwrap();
    }

    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
        Err(e) => panic!("http_req_raw read failed: {e}"),
    }
    let split_pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response terminator");
    let hdr_str = String::from_utf8_lossy(&raw[..split_pos]).to_string();
    let status_code = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status_code, hdr_str, raw[(split_pos + 4)..].to_vec())
}

#[tokio::test]
async fn p4_1_watch_mission_control_dashboard_and_remote_actions() {
    let rec_ready = Arc::new(AtomicBool::new(false));
    let (base_url, _srv) = start_phase4_server(rec_ready).await;
    let env = Phase4Env::new("watch");

    env.run_ok(&[
        "--session",
        "mc-demo",
        "open",
        &format!("{base_url}/app"),
    ]);

    let watch_port = find_free_port();
    let mut watch_child = StdCommand::new(Phase4Env::bin())
        .args(["watch", "--port", &watch_port.to_string(), "--no-open"])
        .current_dir(&env.project_dir)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("PLAYRIGHT_SESSION")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright watch");

    let stdout = watch_child.stdout.take().unwrap();
    let _guard = ChildGuard(watch_child);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(idx) = line.find("?token=") {
                let tok = line[(idx + 7)..].trim().to_string();
                let _ = tx.send(tok);
                break;
            }
        }
    });

    let token = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("watch should print tokenized URL");

    // 1. Unauthenticated access must return 401
    let (unauth_code, _, _) = http_req(watch_port, "GET", "/api/overview", None, None).await;
    assert_eq!(unauth_code, 401, "expected 401 without token");

    // 2. Authenticated overview lists mc-demo with last_frame_path
    let (ov_code, _, ov_body) =
        http_req(watch_port, "GET", "/api/overview", Some(&token), None).await;
    assert_eq!(ov_code, 200);
    let ov_json: Value = serde_json::from_slice(&ov_body).unwrap();
    let sessions = ov_json["sessions"].as_array().unwrap();
    let demo_sess = sessions
        .iter()
        .find(|s| s["session_id"] == "mc-demo")
        .expect("mc-demo listed in watch overview");
    assert!(
        demo_sess["last_frame_path"].as_str().is_some(),
        "expected last_frame_path in SessionSummary: {ov_json}"
    );

    // 3. Frame streaming + traversal protection
    let (fr_code, _, fr_bytes) =
        http_req(watch_port, "GET", "/api/frame?id=mc-demo", Some(&token), None).await;
    assert_eq!(fr_code, 200);
    assert!(fr_bytes.starts_with(b"RIFF"), "expected valid WebP frame");
    let (bad_fr, _, _) =
        http_req(watch_port, "GET", "/api/frame?id=../evil", Some(&token), None).await;
    assert_eq!(bad_fr, 400);

    // 4. Remote canvas click_at updates page state
    let rect_raw = env.run_ok(&[
        "--session",
        "mc-demo",
        "eval",
        "(() => { const r = document.getElementById('ping-btn').getBoundingClientRect(); return { x: r.left + r.width/2, y: r.top + r.height/2 }; })()",
    ]);
    let rect: Value = serde_json::from_str(&rect_raw).unwrap();
    let cx = rect["x"].as_f64().unwrap();
    let cy = rect["y"].as_f64().unwrap();

    let (act_code, _, act_body) = http_req(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        Some(&json!({
            "session_id": "mc-demo",
            "action": "click_at",
            "x": cx,
            "y": cy
        })),
    )
    .await;
    assert_eq!(act_code, 200);
    let act_json: Value = serde_json::from_slice(&act_body).unwrap();
    assert_eq!(act_json["status"], "ok", "{act_json}");

    let out_txt = env.run_ok(&[
        "--session",
        "mc-demo",
        "eval",
        "document.getElementById('out').textContent",
    ]);
    assert!(out_txt.contains("clicked"), "expected click_at effect: {out_txt}");

    // 5. Remote auth_save and export_test from Mission Control
    let (_, _, save_body) = http_req(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        Some(&json!({
            "session_id": "mc-demo",
            "action": "auth_save",
            "name": "mc-saved"
        })),
    )
    .await;
    let save_json: Value = serde_json::from_slice(&save_body).unwrap();
    assert_eq!(save_json["status"], "ok", "{save_json}");

    let (_, _, exp_body) = http_req(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        Some(&json!({
            "session_id": "mc-demo",
            "action": "export_test",
            "test_name": "mission control flow"
        })),
    )
    .await;
    let exp_json: Value = serde_json::from_slice(&exp_body).unwrap();
    let code_str = exp_json["data"]["payload"]["code"].as_str().unwrap_or("");
    assert!(code_str.contains("@crewkit/playright"), "{exp_json}");

    println!("[PASS P4-1] Mission Control (`playright watch`): 401 auth gate, WebP streaming, remote click_at, auth_save, and export_test passed");
}

#[tokio::test]
async fn p4_2_auth_login_takeover_and_headful_recorder() {
    let _headed = headed_test_guard();
    let rec_ready = Arc::new(AtomicBool::new(false));
    let (base_url, _srv) = start_phase4_server(Arc::clone(&rec_ready)).await;
    let env = Phase4Env::new("authrec");

    // 1. Human-in-the-loop `auth login --wait-url` (focus-free --headless-test)
    let login_raw = env.run_ok(&[
        "--json",
        "auth",
        "login",
        "vip",
        &format!("{base_url}/login"),
        "--wait-url",
        "**/welcome*",
        "--headless-test",
    ]);
    let login_val: Value = serde_json::from_str(&login_raw).unwrap();
    assert_eq!(login_val["name"], "vip");
    assert_eq!(login_val["cookie_count"], 1);

    let prof_path = env.runtime_dir.join("profiles").join("vip.json");
    let prof_mode = std::fs::metadata(&prof_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(prof_mode & 0o077, 0);

    env.run_ok(&[
        "--session",
        "vip-verify",
        "open",
        &format!("{base_url}/dashboard"),
        "--as",
        "vip",
        "--no-snap",
    ]);
    let ck = env.run_ok(&[
        "--session",
        "vip-verify",
        "eval",
        "JSON.stringify({ cookie: document.getElementById('vip-ck').textContent, ls: localStorage.getItem('vip_role') })",
    ]);
    assert!(ck.contains("pr_vip=oauth-ok"), "missing vip cookie: {ck}");

    // 2. Interactive `playright record`
    let rec_spec = env.project_dir.join("tests").join("rec-out.spec.ts");
    let mut rec_child = StdCommand::new(Phase4Env::bin())
        .args([
            "record",
            &format!("{base_url}/rec"),
            "-o",
            "tests/rec-out.spec.ts",
            "--as",
            "vip",
            "--name",
            "recorded vip flow",
            "--headless-test",
        ])
        .current_dir(&env.project_dir)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("PLAYRIGHT_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright record");

    let mut rec_stdin = rec_child.stdin.take().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !rec_ready.load(Ordering::Acquire) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for /rec simulated DOM actions"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    rec_stdin.write_all(b"\n").unwrap();
    rec_stdin.flush().unwrap();
    drop(rec_stdin);

    let rec_out = rec_child.wait_with_output().unwrap();
    assert!(
        rec_out.status.success(),
        "playright record failed: {}",
        String::from_utf8_lossy(&rec_out.stderr)
    );
    let rec_code = std::fs::read_to_string(&rec_spec).unwrap();
    assert!(rec_code.contains("@crewkit/playright"), "{rec_code}");
    assert!(rec_code.contains("test.use({ as: \"vip\" })"), "{rec_code}");
    assert!(rec_code.contains("recorded vip flow"), "{rec_code}");
    assert!(rec_code.contains("fill(\"demo@playright.dev\")"), "{rec_code}");
    assert!(rec_code.contains("click()"), "{rec_code}");

    let rec_run_raw = env.run_ok(&["test", "tests/rec-out.spec.ts", "--json"]);
    let rec_run_json: Value = serde_json::from_str(&rec_run_raw).unwrap();
    assert_eq!(rec_run_json["stats"]["passed"], 1, "{rec_run_raw}");
    assert_eq!(rec_run_json["stats"]["failed"], 0, "{rec_run_raw}");

    println!("[PASS P4-2] `auth login --wait-url` (0600 vault -> daemon restore) + `playright record` -> `playright test` (1/1 passed)");
}

#[tokio::test]
async fn p4_3_init_migrate_and_dist_sdk_verification() {
    let rec_ready = Arc::new(AtomicBool::new(false));
    let (base_url, _srv) = start_phase4_server(rec_ready).await;
    let env = Phase4Env::with_shared_daemon("initmig");

    // 1. Verify dist/ JS & d.ts self-contained package
    let sdk_dist = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/test/dist"
    ));
    let dts = std::fs::read_to_string(sdk_dist.join("index.d.ts")).unwrap();
    assert!(
        !dts.contains(".ts'") && !dts.contains(".ts\""),
        "dist/index.d.ts must not contain raw .ts imports"
    );
    assert!(dts.contains("export declare const test"), "missing test export");
    assert!(dts.contains("export declare const expect"), "missing expect export");
    assert!(dts.contains("export declare function defineConfig"), "missing defineConfig export");

    // 2. Test `playright init --yes`
    let init_dir = env.project_dir.join("fresh-app");
    env.run_ok(&["init", "--yes", "--dir", init_dir.to_str().unwrap()]);
    assert!(init_dir.join("playright.config.ts").exists());
    assert!(init_dir.join("tests").join("example.spec.ts").exists());
    assert!(init_dir
        .join("node_modules")
        .join("@crewkit")
        .join("playright")
        .exists());

    // 3. Test `playright migrate` on a legacy Playwright project and run `playright test`
    let mig_dir = env.project_dir.join("legacy-pw");
    std::fs::create_dir_all(mig_dir.join("tests")).unwrap();
    std::fs::write(
        mig_dir.join("playwright.config.ts"),
        r#"import { defineConfig, devices } from '@playwright/test';

export default defineConfig({
  testDir: './tests',
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
  ],
});
"#,
    )
    .unwrap();
    std::fs::write(
        mig_dir.join("tests").join("legacy.spec.ts"),
        format!(
            r#"import {{ test, expect }} from '@playwright/test';

test('migrated Playwright spec executes cleanly', async ({{ page }}) => {{
  await page.goto('{base_url}/app');
  await expect(page.locator('#hdr')).toHaveText('Mission App');
}});
"#
        ),
    )
    .unwrap();

    env.run_ok(&["migrate", "--dir", mig_dir.to_str().unwrap()]);
    let migrated_spec = std::fs::read_to_string(mig_dir.join("tests").join("legacy.spec.ts")).unwrap();
    assert!(migrated_spec.contains("@crewkit/playright"), "{migrated_spec}");
    assert!(mig_dir.join("playright.config.ts").exists());

    let run_out = env.run_in_dir(&mig_dir, &["test", "--json"]);
    let stdout = String::from_utf8_lossy(&run_out.stdout).to_string();
    assert!(
        run_out.status.success(),
        "migrated suite failed:\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["stats"]["passed"], 1, "{stdout}");
    assert_eq!(parsed["stats"]["failed"], 0, "{stdout}");

    println!("[PASS P4-3] `dist/index.d.ts`, `playright init`, and `playright migrate -> playright test` (1/1 passed) verified");
}

#[tokio::test]
async fn p4_4_beton_phase4_security_headful_and_sdk_regressions() {
    let _headed = headed_test_guard();
    let rec_ready = Arc::new(AtomicBool::new(false));
    let (base_url, _srv) = start_phase4_server(Arc::clone(&rec_ready)).await;
    let env = Phase4Env::new("p4beton");

    // 1. Retina viewport capsule + delayed telemetry preservation under watch polling
    env.run_ok(&[
        "--session",
        "watch-ret",
        "open",
        &format!("{base_url}/app"),
        "--viewport",
        "1280x800@2",
    ]);
    env.run_ok(&[
        "--session",
        "watch-ret",
        "eval",
        "(() => { setTimeout(() => console.error('beton-agent-telemetry'), 120); return 'armed'; })()",
    ]);
    tokio::time::sleep(Duration::from_millis(320)).await;

    let watch_port = find_free_port();
    let mut watch_child = StdCommand::new(Phase4Env::bin())
        .args(["watch", "--port", &watch_port.to_string(), "--no-open"])
        .current_dir(&env.project_dir)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("PLAYRIGHT_SESSION")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright watch");

    let stdout = watch_child.stdout.take().unwrap();
    let _watch_guard = ChildGuard(watch_child);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(idx) = line.find("?token=") {
                let tok = line[(idx + 7)..].trim().to_string();
                let _ = tx.send(tok);
                break;
            }
        }
    });
    let token = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("watch tokenized URL");

    // 1a. Token bootstrap 302 redirect scrubs URL token & sets HttpOnly SameSite=Strict cookie
    let (redir_code, redir_hdrs, _) =
        http_req_raw(watch_port, "GET", &format!("/?token={token}"), None, None, None, None, None, None).await;
    assert_eq!(redir_code, 302, "{redir_hdrs}");
    assert!(redir_hdrs.contains("Location: /"), "{redir_hdrs}");
    assert!(redir_hdrs.contains("pr_watch_tok="), "{redir_hdrs}");

    let (html_code, html_hdrs, _) = http_req_raw(
        watch_port,
        "GET",
        "/",
        None,
        Some(&format!("pr_watch_tok={token}")),
        None,
        None,
        None,
        None,
    )
    .await;
    assert_eq!(html_code, 200, "{html_hdrs}");
    assert!(html_hdrs.contains("Content-Security-Policy:"), "{html_hdrs}");
    assert!(html_hdrs.contains("Referrer-Policy: no-referrer"), "{html_hdrs}");

    // 1b. Cross-port CSRF hardening on POST /api/action
    let payload = serde_json::to_vec(&json!({ "session_id": "watch-ret", "action": "snap" })).unwrap();
    let (cookie_only_code, _, _) = http_req_raw(
        watch_port,
        "POST",
        "/api/action",
        None,
        Some(&format!("pr_watch_tok={token}")),
        None,
        Some("application/json"),
        None,
        Some(payload.clone()),
    )
    .await;
    assert_eq!(cookie_only_code, 401, "cookie-only POST /api/action must be rejected");

    let (bad_origin_code, _, _) = http_req_raw(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        None,
        Some("http://127.0.0.1:3000"),
        Some("application/json"),
        None,
        Some(payload.clone()),
    )
    .await;
    assert_eq!(bad_origin_code, 403, "cross-port Origin must be rejected");

    let (bad_ctype_code, _, _) = http_req_raw(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        None,
        None,
        Some("text/plain"),
        None,
        Some(payload),
    )
    .await;
    assert_eq!(bad_ctype_code, 415, "non-JSON Content-Type must be rejected");

    let (too_big_code, _, _) = http_req_raw(
        watch_port,
        "POST",
        "/api/action",
        Some(&token),
        None,
        None,
        Some("application/json"),
        Some(3_000_000),
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(too_big_code, 413, "oversized Content-Length must return 413");

    // 1c. Non-intrusive /api/session exposes CSS viewport dimensions & preserves agent telemetry_delta
    let (sess_code, _, sess_body) =
        http_req(watch_port, "GET", "/api/session?id=watch-ret", Some(&token), None).await;
    assert_eq!(sess_code, 200);
    let sess_json: Value = serde_json::from_slice(&sess_body).unwrap();
    assert_eq!(sess_json["capsule"]["viewport_width"], 1280, "{sess_json}");
    assert_eq!(sess_json["capsule"]["viewport_height"], 800, "{sess_json}");

    let eval_raw = env.run_ok(&["--session", "watch-ret", "--json", "eval", "1+1"]);
    assert!(
        eval_raw.contains("beton-agent-telemetry"),
        "Mission Control watch must not steal agent telemetry_delta: {eval_raw}"
    );

    // 2. auth login --wait-url initial URL match trap
    let trap_raw = env.run_ok(&[
        "--json",
        "auth",
        "login",
        "trap",
        &format!("{base_url}/login-trap?next=/welcome"),
        "--wait-url",
        "*welcome*",
        "--headless-test",
    ]);
    let trap_val: Value = serde_json::from_str(&trap_raw).unwrap();
    assert_eq!(
        trap_val["cookie_count"], 1,
        "auth login must wait for post-redirect /welcome-final cookie instead of exiting on initial ?next=/welcome: {trap_raw}"
    );

    // 3. playright record captures unblurred `input` event & skips dynamic React `:r1:` id
    rec_ready.store(false, Ordering::Release);
    let rec_spec = env.project_dir.join("tests").join("rec-unblurred.spec.ts");
    let mut rec_child = StdCommand::new(Phase4Env::bin())
        .args([
            "record",
            &format!("{base_url}/rec-unblurred"),
            "-o",
            "tests/rec-unblurred.spec.ts",
            "--name",
            "unblurred dynamic id flow",
            "--headless-test",
        ])
        .current_dir(&env.project_dir)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("PLAYRIGHT_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright record");

    let mut rec_stdin = rec_child.stdin.take().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !rec_ready.load(Ordering::Acquire) {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for /rec-unblurred");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    rec_stdin.write_all(b"\n").unwrap();
    rec_stdin.flush().unwrap();
    drop(rec_stdin);
    let rec_out = rec_child.wait_with_output().unwrap();
    assert!(rec_out.status.success(), "{}", String::from_utf8_lossy(&rec_out.stderr));
    let rec_code = std::fs::read_to_string(&rec_spec).unwrap();
    assert!(
        rec_code.contains("getByPlaceholder(\"Project name\")"),
        "expected getByPlaceholder instead of brittle dynamic :r1: id: {rec_code}"
    );
    assert!(rec_code.contains("fill(\"PlayRight Beton\")"), "{rec_code}");
    let rec_run_raw = env.run_ok(&["test", "tests/rec-unblurred.spec.ts", "--json"]);
    let rec_run_json: Value = serde_json::from_str(&rec_run_raw).unwrap();
    assert_eq!(rec_run_json["stats"]["passed"], 1, "{rec_run_raw}");

    // 4. Migrate with `devices['Pixel 5']`, tuple reporters, `forbidOnly`, and `*.page.ts` line filter
    let mig_adv = env.project_dir.join("mig-adv");
    std::fs::create_dir_all(mig_adv.join("tests")).unwrap();
    std::fs::write(
        mig_adv.join("playwright.config.ts"),
        r#"import { devices, defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: './tests',
  forbidOnly: true,
  reporter: [['html'], ['list']],
  projects: [
    { name: 'pixel', use: { ...devices['Pixel 5'] } },
  ],
});
"#,
    )
    .unwrap();
    std::fs::write(
        mig_adv.join("tests").join("login.page.ts"),
        format!(
            r#"import {{ test, expect }} from '@playwright/test';

export function registerPixelTest() {{
  test('helper in *.page.ts keeps exact caller line', async ({{ page }}) => {{
    await page.goto('{base_url}/app');
    await expect(page.locator('#hdr')).toHaveText('Mission App');
  }});
}}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        mig_adv.join("tests").join("flow.spec.ts"),
        format!(
            r#"import {{ test, expect }} from '@playwright/test';
import {{ registerPixelTest }} from './login.page.ts';

registerPixelTest();

test('target pixel flow test', async ({{ page }}) => {{
  await page.goto('{base_url}/app');
  await expect(page.locator('#hdr')).toHaveText('Mission App');
}});
"#
        ),
    )
    .unwrap();

    env.run_ok(&["migrate", "--dir", mig_adv.to_str().unwrap()]);
    let run_adv = env.run_in_dir(&mig_adv, &["test", "--json"]);
    let adv_stdout = String::from_utf8_lossy(&run_adv.stdout).to_string();
    assert!(
        run_adv.status.success(),
        "advanced migrated test failed:\nstdout:\n{adv_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&run_adv.stderr)
    );
    let adv_json: Value = serde_json::from_str(&adv_stdout).unwrap();
    assert_eq!(adv_json["stats"]["passed"], 2, "{adv_stdout}");
    assert_eq!(adv_json["stats"]["failed"], 0, "{adv_stdout}");
    let helper_test = adv_json["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "helper in *.page.ts keeps exact caller line")
        .expect("helper test result");
    assert_eq!(
        helper_test["line"], 4,
        "callerLine must report line 4 inside login.page.ts (not skip *.page.ts): {adv_stdout}"
    );

    println!("[PASS P4-4] CSRF/413/302 Mission Control, Retina/telemetry-safe watch, wait-url trap, unblurred `:r1:` recorder & Pixel5/page.ts migration passed");
}
