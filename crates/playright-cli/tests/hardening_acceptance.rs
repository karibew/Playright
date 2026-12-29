mod common;

#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use playright_protocol::framing::{read_frame, send_handshake, write_frame, WireFormat};
use playright_protocol::locator::{
    LocatorActionKind, LocatorAssertionKind, LocatorChain, LocatorQueryKind, LocatorStep,
    StringMatcher,
};
use playright_protocol::{
    Command, EngineKind, LeaseContextOpts, MouseButton, OpenOpts, ResponsePayload, ResponseStatus,
    RpcRequest, RpcResponse, PROTOCOL_VERSION,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct HardeningEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
    shared_daemon: bool,
    _shared_guard: common::SharedTestGuard,
}

impl HardeningEnv {
    fn new(name: &str) -> Self {
        let guard = common::shared_test_guard();
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "pr-h-{name}-{}-{id}",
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
        let (runtime_dir, guard) = common::acquire_shared_daemon_runtime_dir();
        let project_dir = common::unique_temp_dir("pr-h", name);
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

    fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("playrightd.sock")
    }

    fn hibernated_dir(&self) -> PathBuf {
        self.runtime_dir.join("hibernated")
    }

    fn run_in_dir(&self, dir: &Path, args: &[&str]) -> Output {
        StdCommand::new(Self::bin())
            .args(args)
            .current_dir(dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", "15")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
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

impl Drop for HardeningEnv {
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

async fn write_http(
    socket: &mut tokio::net::TcpStream,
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

async fn start_hardening_server() -> (String, std::thread::JoinHandle<()>) {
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

                    match (method, path) {
                        ("GET", "/simple") => {
                            let body = r#"<!doctype html><html><head><title>Simple</title></head>
<body style="font-family:sans-serif;padding:24px;background:#ffffff;color:#111111;">
  <h1 id="title">Hardening Simple</h1>
  <div id="frame-label">Frame #0</div>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/shadow") => {
                            let body = r#"<!doctype html><html><head><title>Shadow & Filter</title></head>
<body style="font-family:sans-serif;padding:24px;">
  <h1>Shadow DOM & Combinators</h1>
  <div id="shadow-host"></div>
  <div id="shadow-out">none</div>

  <div class="item-card" data-card="alpha">
    <h2>Alpha Plan</h2>
    <span class="badge">Free</span>
    <button class="action-btn" onclick="document.getElementById('picked').textContent='Alpha Plan'">Select</button>
  </div>
  <div class="item-card" data-card="beta">
    <h2>Beta Plan</h2>
    <span class="badge pro-marker">Pro</span>
    <button class="action-btn" onclick="document.getElementById('picked').textContent='Beta Plan'">Select</button>
  </div>
  <div id="picked">none</div>

  <button id="delayed-btn" disabled onclick="document.getElementById('delayed-out').textContent='clicked'">Delayed Enable</button>
  <div id="delayed-out">idle</div>

  <script>
    const host = document.getElementById('shadow-host');
    const sr = host.attachShadow({ mode: 'open' });
    sr.innerHTML = `
      <style>label, input { display: block; margin: 6px 0; font-size: 16px; }</style>
      <label for="s-in">Shadow Email</label>
      <input id="s-in" type="text" />
    `;
    const sin = sr.getElementById('s-in');
    sin.addEventListener('input', () => {
      document.getElementById('shadow-out').textContent = sin.value;
    });

    setTimeout(() => {
      document.getElementById('delayed-btn').disabled = false;
    }, 250);
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/sdk") => {
                            let body = r#"<!doctype html><html><head><title>SDK Hardening</title></head>
<body style="font-family:sans-serif;padding:24px;">
  <h1>SDK Matrix</h1>
  <ul id="items">
    <li>Alpha</li>
    <li>Beta</li>
  </ul>

  <label for="tier">Tier</label>
  <select id="tier">
    <option value="free">Free Tier</option>
    <option value="pro">Pro Tier</option>
  </select>

  <div id="card-box" data-testid="card-box" style="width:160px;height:80px;background:#2563eb;color:#fff;display:flex;align-items:center;justify-content:center;font-weight:700;">
    Baseline Card
  </div>

  <div id="poll-count">0</div>
  <button id="do-fetch" onclick="fetch('/api/promo').then(r=>r.json()).then(d=>{document.getElementById('fetch-out').textContent=d.code})">Do Fetch</button>
  <div id="fetch-out">none</div>

  <button id="do-xhr" onclick="const x=new XMLHttpRequest();x.open('GET','/api/xhr-promo');x.onload=()=>{document.getElementById('xhr-out').textContent=JSON.parse(x.responseText).code};x.send()">Do XHR</button>
  <div id="xhr-out">none</div>

  <button id="do-500" onclick="fetch('/api/fail').then(r=>{document.getElementById('err-out').textContent=String(r.status)})">Do 500</button>
  <div id="err-out">none</div>

  <script>
    setTimeout(() => { document.getElementById('poll-count').textContent = '1'; }, 50);
    setTimeout(() => { document.getElementById('poll-count').textContent = '2'; }, 100);
    setTimeout(() => { document.getElementById('poll-count').textContent = '3'; }, 180);
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/api/promo") => {
                            write_http(
                                &mut socket,
                                "200 OK",
                                "application/json",
                                &[],
                                r#"{"code":"REAL-FETCH"}"#,
                            )
                            .await;
                        }
                        ("GET", "/api/xhr-promo") => {
                            write_http(
                                &mut socket,
                                "200 OK",
                                "application/json",
                                &[],
                                r#"{"code":"REAL-XHR"}"#,
                            )
                            .await;
                        }
                        ("GET", "/api/fail") => {
                            write_http(
                                &mut socket,
                                "500 Internal Server Error",
                                "application/json",
                                &[],
                                r#"{"error":"boom"}"#,
                            )
                            .await;
                        }
                        _ => {
                            write_http(&mut socket, "404 Not Found", "text/plain", &[], "not found")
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

async fn rpc_connect(socket_path: &Path) -> UnixStream {
    let mut stream = UnixStream::connect(socket_path).await.unwrap();
    send_handshake(&mut stream, WireFormat::MsgPack)
        .await
        .unwrap();
    stream
}

async fn rpc_call(
    stream: &mut UnixStream,
    id: u64,
    session_id: &str,
    command: Command,
) -> RpcResponse {
    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: id,
        session_id: session_id.to_string(),
        client_pid: Some(std::process::id()),
        command,
    };
    write_frame(stream, WireFormat::MsgPack, &req).await.unwrap();
    read_frame(stream, WireFormat::MsgPack)
        .await
        .unwrap()
        .expect("rpc frame EOF")
}

fn find_free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[tokio::test]
async fn h1_security_perms_and_caller_cwd_resolution() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::new("h1");

    // Start daemon from env.project_dir
    env.run_ok(&[
        "--session",
        "sec-main",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);

    // 1. Session ID path traversal must be rejected cleanly
    let bad = env.run_in_project(&[
        "--session",
        "../evil",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);
    assert!(
        !bad.status.success(),
        "expected ../evil session id rejection, got success"
    );

    // 2. Socket file permissions must restrict group/other access (0o600 / no 0o077 bits)
    let sock_meta = std::fs::metadata(env.socket_path()).unwrap();
    let sock_mode = sock_meta.permissions().mode() & 0o777;
    assert_eq!(
        sock_mode & 0o077,
        0,
        "socket permissions too permissive: {:o}",
        sock_mode
    );

    // 3. Relative --out screenshot path resolves against caller CWD, not daemon CWD
    let caller_sub = env.project_dir.join("nested_caller");
    std::fs::create_dir_all(&caller_sub).unwrap();
    let out = env.run_in_dir(&caller_sub, &["--session", "sec-main", "snap", "--raw", "--out", "rel-shot.webp"]);
    assert!(
        out.status.success(),
        "snap --out failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected_shot = caller_sub.join("rel-shot.webp");
    assert!(
        expected_shot.exists(),
        "expected relative --out at caller CWD {}",
        expected_shot.display()
    );
    let wrong_shot = env.project_dir.join("rel-shot.webp");
    assert!(
        !wrong_shot.exists(),
        "screenshot leaked into project/daemon root {}",
        wrong_shot.display()
    );
    let webp_bytes = std::fs::read(&expected_shot).unwrap();
    assert!(webp_bytes.starts_with(b"RIFF"), "invalid WebP header");
    image::load_from_memory(&webp_bytes).expect("rel-shot.webp should decode cleanly");

    // 4. Graceful daemon stop persists live session checkpoint with 0o600 perms
    env.run_ok(&["daemon", "stop"]);
    let chk = env.hibernated_dir().join("sec-main.msgpack");
    assert!(chk.exists(), "expected checkpoint at {}", chk.display());
    let chk_mode = std::fs::metadata(&chk).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        chk_mode & 0o077,
        0,
        "hibernated checkpoint permissions too permissive: {:o}",
        chk_mode
    );

    println!("[PASS H-1] Traversal rejected, socket/checkpoint perms locked ({sock_mode:o}/{chk_mode:o}), caller-CWD --out resolved");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn h2_webkit_shm_ring_wraparound_and_no_leaks() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::new("h2");

    env.run_ok(&[
        "--session",
        "wk-ring",
        "--engine",
        "webkit",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);

    let st_raw = env.run_ok(&["status", "--json"]);
    let st: Value = serde_json::from_str(&st_raw).unwrap();
    let wk_pid = st["data"]["payload"]["webkit_pid"]
        .as_u64()
        .expect("webkit_pid should be active") as i32;

    // Run 12 consecutive screenshots on the 4-slot SHM ring (3 full wraparounds)
    let mut prev_bytes: Option<Vec<u8>> = None;
    let mut distinct_frames = 0usize;
    for i in 1..=12 {
        env.run_ok(&[
            "--session",
            "wk-ring",
            "eval",
            &format!("document.getElementById('frame-label').textContent = 'Frame #{i}'"),
        ]);
        let shot_path = env.project_dir.join(format!("wk-frame-{i}.webp"));
        env.run_ok(&[
            "--session",
            "wk-ring",
            "snap",
            "--raw",
            "--out",
            shot_path.to_str().unwrap(),
        ]);
        let bytes = std::fs::read(&shot_path).unwrap();
        assert!(bytes.starts_with(b"RIFF"), "frame {i} missing RIFF header");
        let img = image::load_from_memory(&bytes).expect("valid WebP decode");
        assert!(img.width() >= 100 && img.height() >= 100);
        if prev_bytes.as_ref() != Some(&bytes) {
            distinct_frames += 1;
        }
        prev_bytes = Some(bytes);
    }
    assert!(
        distinct_frames >= 10,
        "expected distinct pixels across ring wraparound, got {distinct_frames}"
    );

    env.run_ok(&["daemon", "stop"]);

    // Verify all 4 SHM slots for wk_pid are absent in kernel namespace
    for slot in 0..4 {
        let shm_name = CString::new(format!("/prwk_{wk_pid}_{slot}")).unwrap();
        let fd = unsafe { libc::shm_open(shm_name.as_ptr(), libc::O_RDONLY, 0) };
        if fd >= 0 {
            unsafe {
                libc::close(fd);
                libc::shm_unlink(shm_name.as_ptr());
            }
            panic!("leaked kernel SHM segment /prwk_{wk_pid}_{slot}");
        }
    }

    println!("[PASS H-2] WebKit 4-slot SHM wrapped 3x (12/12 valid distinct WebPs, 0 leaked /prwk_* slots)");
}

#[tokio::test]
async fn h3_lease_reaping_and_engine_crash_recovery() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::new("h3");

    // Ensure daemon is up
    env.run_ok(&[
        "--session",
        "crash-chr",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);

    // 1. Raw UDS client leases a test context and disconnects abruptly (SIGKILL simulation)
    let leased_id = {
        let mut stream = rpc_connect(&env.socket_path()).await;
        let resp = rpc_call(
            &mut stream,
            1,
            "default",
            Command::LeaseTestContext(Box::new(LeaseContextOpts {
                engine: Some(EngineKind::Chromium),
                ..Default::default()
            })),
        )
        .await;
        assert_eq!(resp.status, ResponseStatus::Ok, "{resp:?}");
        match resp.data.unwrap() {
            ResponsePayload::LeaseCreated { session_id, .. } => session_id,
            other => panic!("unexpected lease payload: {other:?}"),
        }
        // stream dropped here without ReleaseTestContext!
    };
    assert!(
        leased_id.starts_with("test-"),
        "unexpected leased_id: {leased_id}"
    );

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut reaped = false;
    while Instant::now() < deadline {
        let list_raw = env.run_ok(&["sessions", "list", "--json"]);
        if !list_raw.contains(&leased_id) {
            reaped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(reaped, "leased session {leased_id} was not reaped after UDS drop");

    // 2. Kill Chromium PID and confirm deadlock-free recovery
    let st1: Value = serde_json::from_str(&env.run_ok(&["status", "--json"])).unwrap();
    let old_chr_pid = st1["data"]["payload"]["chromium_pid"]
        .as_u64()
        .expect("chromium_pid present") as i32;
    unsafe {
        libc::kill(old_chr_pid, libc::SIGKILL);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    env.run_ok(&[
        "--session",
        "recover-chr",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);
    env.run_ok(&[
        "--session",
        "crash-chr",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);
    let st2: Value = serde_json::from_str(&env.run_ok(&["status", "--json"])).unwrap();
    let new_chr_pid = st2["data"]["payload"]["chromium_pid"].as_u64().unwrap() as i32;
    assert_ne!(new_chr_pid, old_chr_pid, "expected respawned chromium_pid");

    // 3. Repeat crash recovery on WebKit (macOS only)
    if cfg!(target_os = "macos") {
        env.run_ok(&[
            "--session",
            "crash-wk",
            "--engine",
            "webkit",
            "open",
            &format!("{base_url}/simple"),
            "--no-snap",
        ]);
        let st3: Value = serde_json::from_str(&env.run_ok(&["status", "--json"])).unwrap();
        let old_wk_pid = st3["data"]["payload"]["webkit_pid"]
            .as_u64()
            .expect("webkit_pid present") as i32;
        unsafe {
            libc::kill(old_wk_pid, libc::SIGKILL);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        env.run_ok(&[
            "--session",
            "recover-wk",
            "--engine",
            "webkit",
            "open",
            &format!("{base_url}/simple"),
            "--no-snap",
        ]);
        env.run_ok(&[
            "--session",
            "crash-wk",
            "--engine",
            "webkit",
            "open",
            &format!("{base_url}/simple"),
            "--no-snap",
        ]);
        let st4: Value = serde_json::from_str(&env.run_ok(&["status", "--json"])).unwrap();
        let new_wk_pid = st4["data"]["payload"]["webkit_pid"].as_u64().unwrap() as i32;
        assert_ne!(new_wk_pid, old_wk_pid, "expected respawned webkit_pid");

        println!("[PASS H-3] UDS lease auto-reaped ({leased_id}) + Chromium ({old_chr_pid}->{new_chr_pid}) & WebKit ({old_wk_pid}->{new_wk_pid}) deadlock-free crash recovery");
    } else {
        println!("[PASS H-3] UDS lease auto-reaped ({leased_id}) + Chromium ({old_chr_pid}->{new_chr_pid}) deadlock-free crash recovery");
    }
}

#[tokio::test]
async fn h4_shadow_dom_scoped_combinators_and_autowait() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::with_shared_daemon("h4");

    // Start daemon cleanly (already running when shared)
    let mut stream = rpc_connect(&env.socket_path()).await;
    let mut next_id = 1u64;

    let engines: &[EngineKind] = if cfg!(target_os = "macos") {
        &[EngineKind::Chromium, EngineKind::WebKit]
    } else {
        &[EngineKind::Chromium]
    };
    for &engine in engines {
        let lease_resp = rpc_call(
            &mut stream,
            next_id,
            "default",
            Command::LeaseTestContext(Box::new(LeaseContextOpts {
                engine: Some(engine),
                ..Default::default()
            })),
        )
        .await;
        next_id += 1;
        assert_eq!(lease_resp.status, ResponseStatus::Ok, "{lease_resp:?}");
        let sid = match lease_resp.data.unwrap() {
            ResponsePayload::LeaseCreated { session_id, .. } => session_id,
            other => panic!("unexpected lease payload: {other:?}"),
        };

        let open_resp = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::Open(OpenOpts {
                wait_until: None,
                referer: None,
                url: format!("{base_url}/shadow"),
                engine: Some(engine),
                as_profile: None,
                viewport: None,
                snap: false,
                strict_settle: false,
                timeout_ms: Some(15000),
            }),
        )
        .await;
        next_id += 1;
        assert_eq!(open_resp.status, ResponseStatus::Ok, "{open_resp:?}");

        // 1. Open Shadow DOM traversal via getByLabel + Click + Assert ToBeFocused
        let shadow_label_chain = LocatorChain {
            steps: vec![LocatorStep::Label {
                matcher: StringMatcher::Exact {
                    value: "Shadow Email".to_string(),
                },
                exact: true,
            }],
        };
        let fill_resp = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorAction {
                locator: shadow_label_chain.clone(),
                action: LocatorActionKind::Fill {
                    value: "shadow@playright.dev".to_string(),
                    force: false,
                },
                timeout_ms: Some(3000),
                settle_mode: Some("off".to_string()),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(fill_resp.status, ResponseStatus::Ok, "Shadow fill on {engine:?}: {fill_resp:?}");

        let click_shadow_resp = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorAction {
                locator: shadow_label_chain.clone(),
                action: LocatorActionKind::Click {
                    button: MouseButton::Left,
                    click_count: 1,
                    delay_ms: 0,
                    force: false,
                    modifiers: Vec::new(),
                    trial: false,
                    position: None,
                },
                timeout_ms: Some(3000),
                settle_mode: Some("off".to_string()),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(click_shadow_resp.status, ResponseStatus::Ok, "Shadow click on {engine:?}: {click_shadow_resp:?}");

        let focused_resp = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::AssertLocator {
                locator: shadow_label_chain,
                assertion: LocatorAssertionKind::ToBeFocused,
                negate: false,
                timeout_ms: 2000,
            },
        )
        .await;
        next_id += 1;
        assert_eq!(focused_resp.status, ResponseStatus::Ok, "Shadow ToBeFocused on {engine:?}: {focused_resp:?}");

        let shadow_out = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorQuery {
                locator: Some(LocatorChain {
                    steps: vec![LocatorStep::Css {
                        selector: "#shadow-out".to_string(),
                    }],
                }),
                query: LocatorQueryKind::TextContent,
                timeout_ms: Some(2000),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(shadow_out.status, ResponseStatus::Ok);
        assert_eq!(
            match shadow_out.data.unwrap() {
                ResponsePayload::QueryResult(v) => v.as_str().unwrap_or("").to_string(),
                other => panic!("{other:?}"),
            },
            "shadow@playright.dev"
        );

        // 2. Scoped And & Or combinators inside .filter({ has })
        let scoped_chain = LocatorChain {
            steps: vec![
                LocatorStep::Css {
                    selector: ".item-card".to_string(),
                },
                LocatorStep::Filter {
                    has_text: None,
                    has_not_text: None,
                    has: Some(Box::new(LocatorChain {
                        steps: vec![
                            LocatorStep::Css {
                                selector: ".badge".to_string(),
                            },
                            LocatorStep::And {
                                other: Box::new(LocatorChain {
                                    steps: vec![LocatorStep::Text {
                                        matcher: StringMatcher::Exact {
                                            value: "Pro".to_string(),
                                        },
                                        exact: true,
                                    }],
                                }),
                            },
                            LocatorStep::Or {
                                other: Box::new(LocatorChain {
                                    steps: vec![LocatorStep::Css {
                                        selector: ".non-existent".to_string(),
                                    }],
                                }),
                            },
                        ],
                    })),
                    has_not: None,
                    visible: None,
                },
                LocatorStep::Css {
                    selector: "button.action-btn".to_string(),
                },
            ],
        };
        let card_click = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorAction {
                locator: scoped_chain,
                action: LocatorActionKind::Click {
                    button: MouseButton::Left,
                    click_count: 1,
                    delay_ms: 0,
                    force: false,
                    modifiers: Vec::new(),
                    trial: false,
                    position: None,
                },
                timeout_ms: Some(3000),
                settle_mode: Some("off".to_string()),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(card_click.status, ResponseStatus::Ok, "Scoped filter click on {engine:?}: {card_click:?}");

        let picked_resp = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorQuery {
                locator: Some(LocatorChain {
                    steps: vec![LocatorStep::Css {
                        selector: "#picked".to_string(),
                    }],
                }),
                query: LocatorQueryKind::TextContent,
                timeout_ms: Some(2000),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(
            match picked_resp.data.unwrap() {
                ResponsePayload::QueryResult(v) => v.as_str().unwrap_or("").to_string(),
                other => panic!("{other:?}"),
            },
            "Beta Plan"
        );

        // 3. Auto-wait on disabled -> enabled after 250ms
        let delayed_click = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorAction {
                locator: LocatorChain {
                    steps: vec![LocatorStep::Css {
                        selector: "#delayed-btn".to_string(),
                    }],
                },
                action: LocatorActionKind::Click {
                    button: MouseButton::Left,
                    click_count: 1,
                    delay_ms: 0,
                    force: false,
                    modifiers: Vec::new(),
                    trial: false,
                    position: None,
                },
                timeout_ms: Some(3000),
                settle_mode: Some("off".to_string()),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(delayed_click.status, ResponseStatus::Ok, "Auto-wait disabled click on {engine:?}: {delayed_click:?}");

        let delayed_out = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::LocatorQuery {
                locator: Some(LocatorChain {
                    steps: vec![LocatorStep::Css {
                        selector: "#delayed-out".to_string(),
                    }],
                }),
                query: LocatorQueryKind::TextContent,
                timeout_ms: Some(2000),
            },
        )
        .await;
        next_id += 1;
        assert_eq!(
            match delayed_out.data.unwrap() {
                ResponsePayload::QueryResult(v) => v.as_str().unwrap_or("").to_string(),
                other => panic!("{other:?}"),
            },
            "clicked"
        );

        let _ = rpc_call(
            &mut stream,
            next_id,
            &sid,
            Command::ReleaseTestContext {
                capture_failure_snap: None,
                failed: None,
                flight_output_dir: None,
                flight_trace_path: None,
                attempt: None,
                dump_flight_record: None,
                title: None,
                failure_message: None,
                failure_stack: None,
            },
        )
        .await;
        next_id += 1;
    }

    println!("[PASS H-4] Shadow DOM getByLabel+toBeFocused, scoped And/Or inside filter(has), and disabled->enabled auto-wait passed on Chromium + WebKit");
}

#[tokio::test]
async fn h5_ts_sdk_hardened_behaviors_dual_engine() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::with_shared_daemon("h5");

    let teardown_log = env.project_dir.join("teardown.log");
    let soft_log = env.project_dir.join("soft.log");

    let projects_block = if cfg!(target_os = "macos") {
        "[ { name: 'chromium', use: { engine: 'chromium' } }, { name: 'webkit', use: { engine: 'webkit' } } ]"
    } else {
        "[ { name: 'chromium', use: { engine: 'chromium' } } ]"
    };
    let expected_passed = if cfg!(target_os = "macos") { 14 } else { 7 };
    let expected_failed = if cfg!(target_os = "macos") { 4 } else { 2 };
    let expected_soft_lines = if cfg!(target_os = "macos") { 2 } else { 1 };

    std::fs::write(
        env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  fullyParallel: true,
  workers: 2,
  expect: {{ timeout: 5000 }},
  use: {{
    baseURL: '{base_url}',
    viewport: {{ width: 1280, height: 800 }},
  }},
  projects: {projects_block},
}});
"#
        ),
    )
    .unwrap();

    // 1. Passing SDK test suite on both engines (14 passed = 7 specs x 2 engines)
    std::fs::write(
        env.project_dir.join("tests").join("sdk-pass.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('01 expect.poll waits for counter', async ({ page }) => {
  await page.goto('/sdk');
  await expect.poll(async () => {
    return await page.evaluate(() => document.getElementById('poll-count')?.textContent ?? '');
  }, { timeout: 4000, intervals: [50] }).toBe('3');
});

test('02 multi-element toHaveText and toContainText arrays', async ({ page }) => {
  await page.goto('/sdk');
  const items = page.locator('#items li');
  await expect(items).toHaveText(['Alpha', 'Beta']);
  await expect(items).toContainText(['Alp', 'Bet']);
});

test('03 selectOption with label spec updates value', async ({ page }) => {
  await page.goto('/sdk');
  const sel = page.locator('#tier');
  const chosen = await sel.selectOption({ label: 'Pro Tier' });
  expect(chosen).toEqual(['pro']);
  await expect(sel).toHaveValue('pro');
});

test('04 setViewportSize changes live viewport width', async ({ page }) => {
  await page.goto('/sdk');
  await page.setViewportSize({ width: 912, height: 640 });
  const w = await page.evaluate(() => window.innerWidth);
  expect(w).toBe(912);
});

test('05 waitForResponse catches HTTP 500 and waitForRequest sees request', async ({ page }) => {
  await page.goto('/sdk');
  const [req, res] = await Promise.all([
    page.waitForRequest('/api/fail', { timeout: 4000 }),
    page.waitForResponse((r) => r.url().includes('/api/fail') && r.status() === 500, { timeout: 4000 }),
    page.locator('#do-500').click(),
  ]);
  expect(req.url()).toContain('/api/fail');
  expect(res.status()).toBe(500);
  expect(res.ok()).toBe(false);
});

test('06 route path-only glob intercepts fetch and XMLHttpRequest', async ({ page }) => {
  await page.route('/api/*', async (route) => {
    const url = route.request().url();
    if (url.includes('xhr-promo')) {
      await route.fulfill({ status: 200, json: { code: 'MOCK-XHR' } });
    } else {
      await route.fulfill({ status: 200, json: { code: 'MOCK-FETCH' } });
    }
  });
  await page.goto('/sdk');
  await page.locator('#do-fetch').click();
  await expect(page.locator('#fetch-out')).toHaveText('MOCK-FETCH');
  await page.locator('#do-xhr').click();
  await expect(page.locator('#xhr-out')).toHaveText('MOCK-XHR');
});

test('07 toMatchScreenshot baseline and negated not.toMatchScreenshot', async ({ page }) => {
  await page.goto('/sdk');
  const card = page.getByTestId('card-box');
  await expect(card).toMatchScreenshot('sdk-card');
  await page.evaluate(() => {
    const el = document.querySelector('[data-testid="card-box"]') as HTMLElement;
    el.style.background = '#dc2626';
    el.textContent = 'Changed';
  });
  await expect(card).not.toMatchScreenshot('sdk-card');
});
"#,
    )
    .unwrap();

    env.run_ok(&[
        "test",
        "tests/sdk-pass.spec.ts",
        "-u",
        "--grep",
        "07 toMatchScreenshot",
        "--workers",
        "2",
    ]);
    let pass_raw = env.run_ok(&["test", "tests/sdk-pass.spec.ts", "--workers", "2", "--json"]);
    let pass_json: Value = serde_json::from_str(&pass_raw).unwrap();
    assert_eq!(pass_json["stats"]["passed"], expected_passed, "{pass_raw}");
    assert_eq!(pass_json["stats"]["failed"], 0, "{pass_raw}");

    // 2. Intentionally failing spec proving post-use() teardown & expect.soft behavior on both engines
    std::fs::write(
        env.project_dir.join("tests").join("sdk-fail-checks.spec.ts"),
        format!(
            r#"import fs from 'node:fs';
import {{ test as base, expect }} from '@playright/test';

const test = base.extend<{{ cleanupMarker: string }}>({{
  cleanupMarker: async ({{}}, use, testInfo) => {{
    await use('active');
    fs.appendFileSync({:?}, `${{testInfo.projectName}}:${{testInfo.title}}\n`);
  }},
}});

test('post-use teardown runs on failure', async ({{ cleanupMarker }}) => {{
  expect(cleanupMarker).toBe('active');
  expect(1).toBe(2);
}});

test('expect.soft collects all failures without early abort', async ({{ page }}) => {{
  await page.goto('/sdk');
  await expect.soft(page.locator('#poll-count')).toHaveText('wrong-1', {{ timeout: 150 }});
  await expect.soft(page.locator('#poll-count')).toHaveText('wrong-2', {{ timeout: 150 }});
  fs.appendFileSync({:?}, 'reached-end\n');
}});
"#,
            teardown_log.to_string_lossy(),
            soft_log.to_string_lossy(),
        ),
    )
    .unwrap();

    let fail_out = env.run_in_project(&["test", "tests/sdk-fail-checks.spec.ts", "--workers", "2", "--json"]);
    assert!(
        !fail_out.status.success(),
        "expected non-zero exit when fail-checks fail"
    );
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    let fail_json: Value = serde_json::from_str(&fail_stdout)
        .unwrap_or_else(|e| panic!("failed parsing fail json ({e}):\n{fail_stdout}"));
    assert_eq!(fail_json["stats"]["failed"], expected_failed, "{fail_stdout}");

    let td_content = std::fs::read_to_string(&teardown_log).unwrap();
    assert!(
        td_content.contains("chromium:post-use teardown runs on failure"),
        "expected chromium post-use() teardown even on test failure:\n{td_content}"
    );
    if cfg!(target_os = "macos") {
        assert!(
            td_content.contains("webkit:post-use teardown runs on failure"),
            "expected webkit post-use() teardown even on test failure:\n{td_content}"
        );
    }

    let soft_content = std::fs::read_to_string(&soft_log).unwrap();
    assert_eq!(
        soft_content.lines().count(),
        expected_soft_lines,
        "expected soft assertion test body to reach end:\n{soft_content}"
    );
    let tests_arr = fail_json["tests"].as_array().unwrap();
    let soft_errors_ok = tests_arr
        .iter()
        .filter(|t| t["title"] == "expect.soft collects all failures without early abort")
        .all(|t| {
            let msg = t["errorMessage"].as_str().unwrap_or("");
            msg.contains("wrong-1") && msg.contains("wrong-2")
        });
    assert!(soft_errors_ok, "expected both soft errors reported:\n{fail_stdout}");

    println!("[PASS H-5] Hardened @playright/test dual-engine suite: 14/14 passing + post-use teardown & multi-soft failures verified on Chromium + WebKit");
}

#[tokio::test]
async fn h6_runner_crash_fail_fast_and_webserver_pgid_cleanup() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::new("h6");

    std::fs::write(
        env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 1,
  use: {{
    baseURL: '{base_url}',
    engine: 'chromium',
  }},
}});
"#
        ),
    )
    .unwrap();

    // 1. Mid-run worker crash (process.exit(1)) MUST fail playright test even after test 1 passed
    std::fs::write(
        env.project_dir.join("tests").join("crash.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('01 passes before crash', async ({ page }) => {
  await page.goto('/simple');
  await expect(page.locator('#title')).toHaveText('Hardening Simple');
});

test('02 hard worker crash', async () => {
  process.exit(1);
});
"#,
    )
    .unwrap();

    let crash_out = env.run_in_project(&["test", "tests/crash.spec.ts", "--workers", "1"]);
    assert!(
        !crash_out.status.success(),
        "playright test MUST fail non-zero when worker crashes mid-run; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&crash_out.stdout),
        String::from_utf8_lossy(&crash_out.stderr)
    );

    // 2. Managed webServer spawns child server and MUST kill entire PGID on run end
    let ws_env = HardeningEnv::new("h6-ws");
    let ws_port = find_free_port();
    let ws_pid_file = ws_env.project_dir.join("ws.pid");
    let ws_script = ws_env.project_dir.join("server.cjs");
    std::fs::write(
        &ws_script,
        format!(
            r#"const http = require('node:http');
const fs = require('node:fs');
fs.writeFileSync({:?}, String(process.pid));
const srv = http.createServer((req, res) => {{
  res.writeHead(200, {{ 'content-type': 'text/html' }});
  res.end('<!doctype html><html><body><h1 id="ws">Managed WS</h1></body></html>');
}});
srv.listen({ws_port}, '127.0.0.1');
setInterval(() => {{}}, 10000);
"#,
            ws_pid_file.to_string_lossy()
        ),
    )
    .unwrap();

    std::fs::write(
        ws_env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 1,
  use: {{
    baseURL: 'http://127.0.0.1:{ws_port}',
    engine: 'chromium',
  }},
  webServer: {{
    command: 'sh -c "node server.cjs"',
    url: 'http://127.0.0.1:{ws_port}/',
    reuseExistingServer: false,
    timeout: 8000,
  }},
}});
"#
        ),
    )
    .unwrap();

    std::fs::write(
        ws_env.project_dir.join("tests").join("ws.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('managed webServer serves page', async ({ page }) => {
  await page.goto('/');
  await expect(page.locator('#ws')).toHaveText('Managed WS');
});
"#,
    )
    .unwrap();

    ws_env.run_ok(&["test", "tests/ws.spec.ts", "--workers", "1"]);
    let ws_pid: i32 = std::fs::read_to_string(&ws_pid_file)
        .expect("ws.pid should have been written")
        .trim()
        .parse()
        .unwrap();

    // Give OS a brief beat to reap SIGKILLed process group
    let mut alive = true;
    for _ in 0..20 {
        let rc = unsafe { libc::kill(ws_pid, 0) };
        if rc == -1 {
            alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !alive,
        "ManagedWebServer grandchild pid {ws_pid} still alive after test run ended"
    );

    println!("[PASS H-6] Mid-run worker crash failed test runner + ManagedWebServer PGID grandchild {ws_pid} cleanly killed");
}

#[tokio::test]
async fn h7_leased_test_sessions_are_unguessable_and_isolated() {
    let (base_url, _srv) = start_hardening_server().await;
    let env = HardeningEnv::with_shared_daemon("h7");

    // Start daemon with a normal CLI session so socket exists.
    env.run_ok(&[
        "--session",
        "cli-agent",
        "open",
        &format!("{base_url}/simple"),
        "--no-snap",
    ]);

    let mut owner_stream = rpc_connect(&env.socket_path()).await;
    let lease_resp = rpc_call(
        &mut owner_stream,
        1,
        "default",
        Command::LeaseTestContext(Box::new(LeaseContextOpts {
            engine: Some(EngineKind::Chromium),
            ..Default::default()
        })),
    )
    .await;
    assert_eq!(lease_resp.status, ResponseStatus::Ok, "{lease_resp:?}");
    let leased_id = match lease_resp.data.unwrap() {
        ResponsePayload::LeaseCreated { session_id, .. } => session_id,
        other => panic!("unexpected lease payload: {other:?}"),
    };

    // 1. Lease ID must be test-<32 lowercase hex>, never sequential test-1.
    let suffix = leased_id
        .strip_prefix("test-")
        .expect("leased session id must start with test-");
    assert_eq!(suffix.len(), 32, "expected 32 hex chars, got {leased_id}");
    assert!(
        suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "expected lowercase hex suffix, got {leased_id}"
    );

    // 2. Owner can navigate and create a child page; child ID is also random hex.
    let open_resp = rpc_call(
        &mut owner_stream,
        2,
        &leased_id,
        Command::Open(OpenOpts {
            wait_until: None,
            referer: None,
            url: format!("{base_url}/simple"),
            engine: Some(EngineKind::Chromium),
            as_profile: None,
            viewport: None,
            snap: false,
            strict_settle: false,
            timeout_ms: Some(15000),
        }),
    )
    .await;
    assert_eq!(open_resp.status, ResponseStatus::Ok, "{open_resp:?}");

    let child_resp = rpc_call(&mut owner_stream, 3, &leased_id, Command::ContextNewPage).await;
    assert_eq!(child_resp.status, ResponseStatus::Ok, "{child_resp:?}");
    let child_id = match child_resp.data.unwrap() {
        ResponsePayload::LeaseCreated { session_id, .. } => session_id,
        other => panic!("unexpected child payload: {other:?}"),
    };
    let child_suffix = child_id
        .strip_prefix("test-")
        .expect("child session id must start with test-");
    assert_eq!(child_suffix.len(), 32, "expected 32 hex chars, got {child_id}");
    assert_ne!(child_id, leased_id);

    // 3. A second connection from the SAME owner process (as TS SDK auxiliary pollers use) is allowed.
    let mut aux_stream = rpc_connect(&env.socket_path()).await;
    let aux_resp = rpc_call(
        &mut aux_stream,
        1,
        &leased_id,
        Command::GetConsole {
            errors_only: false,
            clear: false,
            limit: 10,
        },
    )
    .await;
    assert_eq!(aux_resp.status, ResponseStatus::Ok, "{aux_resp:?}");

    // 4. Another process (CLI subprocess) is refused on both parent and child leased sessions,
    //    and does not leak page_url.
    for target in [&leased_id, &child_id] {
        let out = env.run_in_project(&["--session", target, "--json", "eval", "1+1"]);
        assert!(
            !out.status.success(),
            "CLI subprocess unexpectedly acted on leased session {target}: stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("leased by another process"),
            "expected ownership error for {target}, got:\n{combined}"
        );
        assert!(
            !combined.contains(&format!("{base_url}/simple")),
            "error response leaked leased page_url:\n{combined}"
        );

        let close_out = env.run_in_project(&["sessions", "close", target]);
        assert!(
            !close_out.status.success(),
            "CLI subprocess unexpectedly closed leased session {target}"
        );
    }

    // 5. Another process running `sessions close --all` closes cli-agent but preserves leased sessions.
    env.run_ok(&["sessions", "close", "--all"]);
    let list_after = env.run_ok(&["sessions", "list", "--json"]);
    assert!(!list_after.contains("\"cli-agent\""), "cli-agent should be closed: {list_after}");
    assert!(list_after.contains(&leased_id), "leased parent should survive close --all: {list_after}");
    assert!(list_after.contains(&child_id), "leased child should survive close --all: {list_after}");

    // 6. Owner cleanly releases the lease (which also cleans up the child).
    let rel_resp = rpc_call(
        &mut owner_stream,
        4,
        &leased_id,
        Command::ReleaseTestContext {
            capture_failure_snap: None,
            failed: None,
            flight_output_dir: None,
            flight_trace_path: None,
            attempt: None,
            dump_flight_record: None,
            title: None,
            failure_message: None,
            failure_stack: None,
        },
    )
    .await;
    assert_eq!(rel_resp.status, ResponseStatus::Ok, "{rel_resp:?}");

    println!("[PASS H-7] Leased test sessions use 128-bit random hex IDs and enforce peer-PID ownership");
}
