use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use image::ImageFormat;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TestEnv {
    runtime_dir: PathBuf,
    max_hot_tabs: usize,
}

impl TestEnv {
    fn new(name: &str, max_hot_tabs: usize) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            runtime_dir: dir,
            max_hot_tabs,
        }
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_playright")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(Self::bin())
            .args(args)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", self.max_hot_tabs.to_string())
            .env("PLAYRIGHT_FREEZE_SECS", "10")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .output()
            .expect("failed to execute playright binary")
    }

    fn run_json(&self, args: &[&str]) -> Value {
        let mut full_args = args.to_vec();
        if !full_args.contains(&"--json") {
            full_args.push("--json");
        }
        let out = self.run(&full_args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "playright {:?} failed:\nstdout: {stdout}\nstderr: {stderr}",
            full_args
        );
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("invalid JSON from {:?}: {e}\nraw stdout:\n{stdout}", full_args)
        })
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

async fn start_test_http_server() -> (String, std::thread::JoinHandle<()>) {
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
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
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
                        ("GET", "/empty.html") => {
                            let body = "<!doctype html><html><head><title>Empty</title></head><body><h1>Ready</h1></body></html>";
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/hmr.html") => {
                            let body = r#"<!doctype html><html><head><title>HMR App</title></head>
<body>
  <div id="status">loading</div>
  <script>
    const es = new EventSource('/_next/webpack-hmr');
    fetch('/api/data').then(r => r.json()).then(d => {
      document.getElementById('status').innerText = d.message;
    });
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/_next/webpack-hmr") => {
                            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n: hmr-open\n\n";
                            let _ = socket.write_all(hdr.as_bytes()).await;
                            // Intentionally keep SSE stream open to simulate Next.js HMR socket.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        ("GET", "/api/data") => {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            write_http(
                                &mut socket,
                                "200 OK",
                                "application/json",
                                &[],
                                r#"{"message":"HMR_SETTLE_OK"}"#,
                            )
                            .await;
                        }
                        ("GET", "/checkout") => {
                            let body = r#"<!doctype html><html><head><title>Checkout</title></head>
<body style="font-family:sans-serif;padding:24px;background:#0f172a;color:#fff;">
  <h1>Checkout</h1>
  <input aria-label="Email" id="email" type="email" placeholder="you@example.com" />
  <input aria-label="Promo code" id="promo" type="text" placeholder="SAVE20" />
  <button id="apply" type="button">Apply</button>
  <div id="result"></div>
  <script>
    document.getElementById('apply').addEventListener('click', async () => {
      const code = document.getElementById('promo').value;
      const res = await fetch('/api/promo', { method: 'POST', body: code });
      const data = await res.json();
      if (!res.ok) {
        console.error('Promo failed: ' + data.error);
        document.getElementById('result').innerText = data.error;
      }
    });
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("POST", "/api/promo") => {
                            write_http(
                                &mut socket,
                                "422 Unprocessable Entity",
                                "application/json",
                                &[],
                                r#"{"error":"COUPON_EXPIRED"}"#,
                            )
                            .await;
                        }
                        ("GET", "/react-remount") => {
                            let body = r#"<!doctype html><html><head><title>Remount</title></head>
<body>
  <button id="swap" type="button">Swap</button>
  <span id="host"><button id="confirm" type="button">Confirm Order</button></span>
  <div id="out">pending</div>
  <script>
    function wire(btn) {
      btn.addEventListener('click', () => {
        document.getElementById('out').innerText = btn.dataset.remounted ? 'REMOUNT_CLICKED' : 'OLD_CLICKED';
      });
    }
    wire(document.getElementById('confirm'));
    window.remountButton = () => {
      const host = document.getElementById('host');
      host.innerHTML = '';
      const fresh = document.createElement('button');
      fresh.type = 'button';
      fresh.innerText = 'Confirm Order';
      fresh.dataset.remounted = 'true';
      wire(fresh);
      host.appendChild(fresh);
    };
  </script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/auth-login") => {
                            let body = r#"<!doctype html><html><head><title>Login</title></head>
<body>
  <div id="logged">ok</div>
  <script>localStorage.setItem('token', 'jwt-123');</script>
</body></html>"#;
                            write_http(
                                &mut socket,
                                "200 OK",
                                "text/html",
                                &[("Set-Cookie", "pr_auth=session-xyz; Path=/; HttpOnly")],
                                body,
                            )
                            .await;
                        }
                        ("GET", "/whoami") => {
                            let body = format!(
                                r#"<!doctype html><html><head><title>WhoAmI</title></head>
<body>
  <div id="cookie">{cookie_hdr}</div>
  <div id="ls"></div>
  <script>document.getElementById('ls').innerText = localStorage.getItem('token') || '';</script>
</body></html>"#
                            );
                            write_http(&mut socket, "200 OK", "text/html", &[], &body).await;
                        }
                        ("GET", "/session-app") => {
                            let body = r#"<!doctype html><html><head><title>Session App</title></head>
<body>
  <input id="draft" type="text" placeholder="Notes" />
  <button id="ping" type="button">Ping</button>
  <script>document.title = 'App ' + location.search;</script>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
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

    let base_url = rx.recv().unwrap();
    (base_url, handle)
}

async fn write_http(
    socket: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        hdr.push_str(&format!("{k}: {v}\r\n"));
    }
    hdr.push_str("\r\n");
    let _ = socket.write_all(hdr.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
}

#[tokio::test]
async fn phase1_acceptance_concurrent_cold_boot_and_core_workflows() {
    let (base_url, _server_thread) = start_test_http_server().await;
    let env = TestEnv::new("core", 4);

    // 1. Concurrent Cold-Boot `flock` Safety: 10 parallel `playright open --no-snap --json`
    let mut handles = Vec::new();
    for i in 0..10 {
        let dir = env.runtime_dir.clone();
        let url = format!("{base_url}/empty.html");
        handles.push(std::thread::spawn(move || {
            let out = Command::new(TestEnv::bin())
                .args(["--session", &format!("boot-{i}"), "open", &url, "--no-snap", "--json"])
                .env("PLAYRIGHT_RUNTIME_DIR", &dir)
                .env("PLAYRIGHT_MAX_HOT_TABS", "4")
                .env_remove("PLAYRIGHT_SESSION")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "concurrent open {i} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let st = env.run_json(&["status"]);
    let daemon_pid = st["data"]["payload"]["daemon_pid"].as_u64().unwrap();
    let chrome_pid = st["data"]["payload"]["chromium_pid"].as_u64().unwrap();
    assert!(daemon_pid > 0 && chrome_pid > 0);
    println!("[PASS 1] 10 concurrent cold starts -> 1 daemon pid={daemon_pid}, 1 Chrome pid={chrome_pid}");

    // Close concurrent boot sessions so warm open benchmark measures clean session
    let _ = env.run_json(&["sessions", "close", "--all"]);

    // Warm open latency probe (after warm pool is active)
    let t_open = Instant::now();
    let _ = env.run_json(&["--session", "warm-probe", "open", &format!("{base_url}/empty.html"), "--no-snap"]);
    println!("[METRIC] Warm open + settle wall time (incl. CLI spawn): {} ms", t_open.elapsed().as_millis());

    // 2. HMR / SSE Smart Settle (must not stall on open /_next/webpack-hmr SSE)
    let t_hmr = Instant::now();
    let hmr_resp = env.run_json(&["--session", "hmr", "open", &format!("{base_url}/hmr.html"), "--no-snap"]);
    let hmr_ms = t_hmr.elapsed().as_millis();
    assert_eq!(hmr_resp["data"]["payload"]["settled"], true, "HMR page should settle");
    let hmr_budget_ms = if std::env::var_os("CI").is_some() { 4000 } else { 1500 };
    assert!(hmr_ms < hmr_budget_ms, "HMR page took too long ({hmr_ms}ms), likely stalled on SSE");
    let dom_txt = env.run_json(&["--session", "hmr", "eval", "document.getElementById('status').innerText"]);
    assert_eq!(dom_txt["data"]["payload"], "HMR_SETTLE_OK");
    println!("[PASS 2] HMR + SSE Smart Settle completed in {hmr_ms} ms");

    // 3. `playright do` Batching + SoM WebP + Telemetry Delta
    let _ = env.run_json(&["--session", "batch", "open", &format!("{base_url}/checkout")]);
    let t_batch = Instant::now();
    let batch_resp = env.run_json(&[
        "--session",
        "batch",
        "do",
        "fill @1 \"dev@playright.dev\"",
        "fill @2 \"BADCODE\"",
        "click @3",
        "--snap",
    ]);
    let batch_ms = t_batch.elapsed().as_millis();
    let frame_path = batch_resp["data"]["payload"]["frame_path"]
        .as_str()
        .expect("missing frame_path");
    let frame_bytes = std::fs::read(frame_path).expect("missing .webp screenshot on disk");
    let decoded = image::load_from_memory_with_format(&frame_bytes, ImageFormat::WebP)
        .expect("frame must decode cleanly as WebP");
    assert_eq!((decoded.width(), decoded.height()), (1280, 800));

    let delta_str = serde_json::to_string(&batch_resp["telemetry_delta"]).unwrap();
    assert!(
        delta_str.contains("COUPON_EXPIRED"),
        "expected HTTP 422 body snippet in telemetry_delta, got: {delta_str}"
    );
    assert!(
        delta_str.contains("Promo failed"),
        "expected console.error in telemetry_delta, got: {delta_str}"
    );
    println!("[PASS 3] playright do 3-step batch + SoM WebP ({} bytes) + Telemetry Delta in {batch_ms} ms", frame_bytes.len());

    // 4. React-Style DOM Replacement `@ref` Resilience
    let remount_snap = env.run_json(&["--session", "remount", "open", &format!("{base_url}/react-remount")]);
    let refs = remount_snap["data"]["payload"]["refs"].as_array().unwrap();
    let confirm_ref = refs
        .iter()
        .find(|r| r["name"].as_str() == Some("Confirm Order"))
        .map(|r| format!("@{}", r["ref_id"].as_u64().unwrap()))
        .expect("Confirm Order ref missing");

    // Replace the button DOM node so original backendNodeId becomes detached
    let _ = env.run_json(&["--session", "remount", "eval", "window.remountButton()"]);
    let _ = env.run_json(&["--session", "remount", "click", &confirm_ref]);
    let out_txt = env.run_json(&["--session", "remount", "eval", "document.getElementById('out').innerText"]);
    assert_eq!(out_txt["data"]["payload"], "REMOUNT_CLICKED");
    println!("[PASS 4] React DOM node replacement @ref resilience verified ({confirm_ref})");

    // 5. Auth Profile Vault (`auth save` & `open --as`)
    let _ = env.run_json(&["--session", "auth-src", "open", &format!("{base_url}/auth-login"), "--no-snap"]);
    let _ = env.run_json(&["--session", "auth-src", "auth", "save", "admin"]);
    let _ = env.run_json(&["--session", "auth-dst", "open", &format!("{base_url}/whoami"), "--as", "admin", "--no-snap"]);
    let cookie_val = env.run_json(&["--session", "auth-dst", "eval", "document.getElementById('cookie').innerText"]);
    let ls_val = env.run_json(&["--session", "auth-dst", "eval", "document.getElementById('ls').innerText"]);
    assert!(
        cookie_val["data"]["payload"]
            .as_str()
            .unwrap_or("")
            .contains("pr_auth=session-xyz"),
        "expected HttpOnly cookie cloned, got {cookie_val}"
    );
    assert_eq!(ls_val["data"]["payload"], "jwt-123");
    println!("[PASS 5] Auth Vault cloned HttpOnly cookie + localStorage in new session");
}

#[tokio::test]
async fn phase1_acceptance_15_session_hibernation_and_ram_budget() {
    let (base_url, _server_thread) = start_test_http_server().await;
    let env = TestEnv::new("mem15", 4);

    // Session s1 sets dynamic localStorage + dirty form input draft before 14 more sessions push it COLD
    let _ = env.run_json(&["--session", "s1", "open", &format!("{base_url}/session-app?s=1")]);
    let _ = env.run_json(&["--session", "s1", "fill", "#draft", "keep-this-draft"]);
    let _ = env.run_json(&["--session", "s1", "eval", "localStorage.setItem('hib_key', 'from-s1-before-sleep')"]);
    let _ = env.run_json(&["--session", "s1", "snap"]);

    for idx in 2..=15 {
        let sid = format!("s{idx}");
        let url = format!("{base_url}/session-app?s={idx}");
        let _ = env.run_json(&["--session", &sid, "open", &url]);
    }

    let sessions_resp = env.run_json(&["sessions", "list"]);
    let list = sessions_resp["data"]["payload"].as_array().unwrap();
    assert_eq!(list.len(), 15);
    let hot_or_frozen = list
        .iter()
        .filter(|s| matches!(s["state"].as_str(), Some("HOT") | Some("FROZEN")))
        .count();
    let cold_count = list
        .iter()
        .filter(|s| s["state"].as_str() == Some("COLD"))
        .count();
    assert!(hot_or_frozen <= 4, "expected <= 4 HOT/FROZEN tabs, got {hot_or_frozen}");
    assert!(cold_count >= 11, "expected >= 11 COLD tabs, got {cold_count}");

    let status_resp = env.run_json(&["status"]);
    let total_rss = status_resp["data"]["payload"]["total_rss_bytes"]
        .as_u64()
        .unwrap();
    let total_mb = total_rss as f64 / (1024.0 * 1024.0);
    println!(
        "[PASS 6A] 15 sessions -> HOT/FROZEN={hot_or_frozen}, COLD={cold_count}, Total RSS={total_mb:.1} MB"
    );
    assert!(
        total_rss < 650 * 1024 * 1024,
        "15-session RSS exceeded 650 MB budget: {total_mb:.1} MB"
    );

    // Rehydrate COLD session s1 transparently on next command and verify state survived
    let rehydrated_snap = env.run_json(&["--session", "s1", "snap"]);
    assert_eq!(
        rehydrated_snap["data"]["payload"]["rehydrated"], true,
        "expected s1 to report rehydrated=true"
    );
    let restored_ls = env.run_json(&["--session", "s1", "eval", "localStorage.getItem('hib_key')"]);
    let restored_draft = env.run_json(&["--session", "s1", "eval", "document.getElementById('draft').value"]);
    assert_eq!(restored_ls["data"]["payload"], "from-s1-before-sleep");
    assert_eq!(restored_draft["data"]["payload"], "keep-this-draft");
    println!("[PASS 6B] Transparent COLD->HOT rehydration preserved localStorage and dirty form draft");
}
