use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Phase2Env {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl Phase2Env {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "playright-p2-{name}-{}-{id}",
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
        }
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_playright")
    }

    fn run_in_project(&self, args: &[&str]) -> Output {
        self.run_in_project_with_env(args, &[])
    }

    fn run_in_project_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(Self::bin());
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", "10")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute playright")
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

impl Drop for Phase2Env {
    fn drop(&mut self) {
        let _ = self.run_in_project(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

async fn start_phase2_server(
    visual_broken: Arc<AtomicBool>,
) -> (String, std::thread::JoinHandle<()>) {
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
                let broken_flag = Arc::clone(&visual_broken);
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
                        ("GET", "/auth-login") => {
                            let body = "<!doctype html><html><body><script>localStorage.setItem('role','customer');</script>Logged</body></html>";
                            write_http(
                                &mut socket,
                                "200 OK",
                                "text/html",
                                &[("Set-Cookie", "pr_user=cust-42; Path=/; HttpOnly")],
                                body,
                            )
                            .await;
                        }
                        ("GET", "/cart") => {
                            let body = format!(
                                r#"<!doctype html><html><head><title>Cart</title></head>
<body>
  <h1>Your Cart</h1>
  <div id="auth-cookie">{cookie_hdr}</div>
  <a href="/checkout">Proceed to Checkout</a>
</body></html>"#
                            );
                            write_http(&mut socket, "200 OK", "text/html", &[], &body).await;
                        }
                        ("GET", "/checkout") => {
                            let body = r#"<!doctype html><html><head><title>Checkout</title></head>
<body style="font-family:sans-serif;padding:24px;">
  <h1>Checkout</h1>
  <div id="spinner">Loading...</div>
  <label for="promo">Promo code</label>
  <input id="promo" type="text" placeholder="Enter coupon" />
  <button type="button" id="apply">Apply</button>
  <div data-testid="order-total">Total: $49.00</div>
  <div class="row-item">Starter Plan <button type="button" class="dup-btn">Select</button></div>
  <div class="row-item">Pro Plan <button type="button" class="dup-btn">Select</button></div>
  <div id="picked"></div>
  <script>
    setTimeout(() => { document.getElementById('spinner').style.display = 'none'; }, 60);
    document.querySelectorAll('.dup-btn').forEach((b, i) => {
      b.addEventListener('click', () => { document.getElementById('picked').innerText = 'picked-' + i; });
    });
    document.getElementById('apply').addEventListener('click', async () => {
      const res = await fetch('/api/promo', { method: 'POST', body: document.getElementById('promo').value });
      const data = await res.json();
      if (!res.ok) {
        console.error('CouponError: ' + (data.error || 'failed'));
        return;
      }
      setTimeout(() => {
        document.querySelector('[data-testid="order-total"]').innerText = data.total;
      }, 100);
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
                        ("GET", "/confirmed") => {
                            let body = r#"<!doctype html><html><body><h1>Order Confirmed</h1><p>Thank you</p></body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/flow-checkout") => {
                            let body = r#"<!doctype html><html><body>
  <h1>Checkout Step</h1>
  <label for="code">Promo code</label>
  <input id="code" type="text" />
  <button type="button" onclick="location.href='/confirmed'">Complete Order</button>
</body></html>"#;
                            write_http(&mut socket, "200 OK", "text/html", &[], body).await;
                        }
                        ("GET", "/visual") => {
                            let is_broken = broken_flag.load(Ordering::Relaxed);
                            let box_color = if is_broken { "#ef4444" } else { "#10b981" };
                            let offset = if is_broken { "24px" } else { "16px" };
                            let body = format!(
                                r#"<!doctype html><html><body style="margin:0;background:#090d16;">
  <div data-testid="card" style="width:200px;height:120px;background:#1e293b;padding:{offset};box-sizing:border-box;">
    <div style="width:80px;height:40px;background:{box_color};"></div>
  </div>
</body></html>"#
                            );
                            write_http(&mut socket, "200 OK", "text/html", &[], &body).await;
                        }
                        ("GET", "/api/ping") => {
                            write_http(
                                &mut socket,
                                "200 OK",
                                "application/json",
                                &[],
                                r#"{"ok":true}"#,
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
async fn phase2_acceptance_suite() {
    let visual_broken = Arc::new(AtomicBool::new(false));
    let (base_url, _srv) = start_phase2_server(Arc::clone(&visual_broken)).await;
    let env = Phase2Env::new("full");

    // Pre-create 'customer' auth profile + 4 background agent sessions (proving concurrent hibernation + test workers < 700MB)
    env.run_ok(&["--session", "agent-1", "open", &format!("{base_url}/auth-login"), "--no-snap"]);
    env.run_ok(&["--session", "agent-1", "auth", "save", "customer"]);
    for i in 2..=4 {
        env.run_ok(&[
            "--session",
            &format!("agent-{i}"),
            "open",
            &format!("{base_url}/cart"),
            "--no-snap",
        ]);
    }

    // Write playright.config.ts
    std::fs::write(
        env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 4,
  expect: {{ timeout: 5000 }},
  use: {{
    baseURL: '{base_url}',
    viewport: {{ width: 1280, height: 800 }},
  }},
}});
"#
        ),
    )
    .unwrap();

    // Criterion 1: 20 parallel tests across 4 files
    for f in 1..=4 {
        let mut spec = String::from("import { test, expect } from '@playright/test';\n\n");
        for t in 1..=5 {
            spec.push_str(&format!(
                r#"test('parallel flow {f}-{t}', async ({{ page, request }}) => {{
  await page.goto('/cart');
  await expect(page.getByRole('heading', {{ name: 'Your Cart' }})).toBeVisible();
  const api = await request.get('/api/ping');
  expect(api.status()).toBe(200);
}});
"#
            ));
        }
        std::fs::write(env.project_dir.join("tests").join(format!("batch_{f}.spec.ts")), spec)
            .unwrap();
    }

    let t_suite = Instant::now();
    let json_out = env.run_ok(&["test", "--workers", "4", "--json"]);
    let suite_ms = t_suite.elapsed().as_millis();
    let parsed: Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["stats"]["passed"], 20);
    assert_eq!(parsed["stats"]["failed"], 0);
    let ram_mb = parsed["stats"]["daemonTotalRssMb"].as_f64().unwrap();
    println!("[PASS P2-1] 20-test parallel suite (--workers=4) passed in {suite_ms} ms | Total RAM = {ram_mb:.1} MB");
    assert!(
        ram_mb < 700.0,
        "20-test parallel suite + background sessions exceeded 700 MB budget: {ram_mb:.1} MB"
    );

    // Clear batch specs so targeted Criterion 2-5 specs run fast
    for f in 1..=4 {
        let _ = std::fs::remove_file(env.project_dir.join("tests").join(format!("batch_{f}.spec.ts")));
    }

    // Criterion 2: Drop-in Playwright API, auth profile (`as`), `test.extend`, `page.route()`, strict mode, MutationObserver
    std::fs::write(
        env.project_dir.join("tests").join("dropin_compat.spec.ts"),
        r#"import { test as base, expect } from '@playright/test';

const test = base.extend<{ couponCode: string }>({
  couponCode: async ({}, use) => {
    await use('SAVE20');
  },
});

test.use({ as: 'customer' });

test('drop-in API: auth, route mocking, filter, MutationObserver, strict mode', async ({ page, couponCode }) => {
  await page.goto('/cart');
  await expect(page.locator('#auth-cookie')).toContainText('pr_user=cust-42');

  await page.getByRole('link', { name: 'Proceed to Checkout' }).click();
  await expect(page).toHaveURL(/\/checkout/);

  // Spinner disappears after 60ms -> caught cleanly by .not.toBeVisible()
  await expect(page.locator('#spinner')).not.toBeVisible();

  // Route mock intercepts POST /api/promo
  await page.route('**/api/promo', async (route) => {
    await route.fulfill({
      status: 200,
      json: { total: 'Total: $39.00' },
    });
  });

  await page.getByLabel('Promo code').fill(couponCode);
  await page.getByRole('button', { name: 'Apply' }).click();

  // Delayed 100ms DOM mutation caught via MutationObserver assertion
  await expect(page.getByTestId('order-total')).toHaveText('Total: $39.00');

  // Filter + strict mode disambiguation
  await page.locator('.row-item').filter({ hasText: 'Pro Plan' }).locator('button').click();
  await expect(page.locator('#picked')).toHaveText('picked-1');

  // Strict mode violation when 2 buttons match .dup-btn
  let strictHit = false;
  try {
    await page.locator('.dup-btn').click({ timeout: 500 });
  } catch (err) {
    strictHit = String(err).includes('strict mode violation');
  }
  expect(strictHit).toBe(true);
});
"#,
    )
    .unwrap();

    env.run_ok(&["test", "tests/dropin_compat.spec.ts"]);
    println!("[PASS P2-2] Drop-in @playright/test API, route mocking, auth, MutationObserver, strict mode passed");

    // Criterion 3: Visual Regression (toMatchScreenshot)
    let _ = std::fs::remove_file(env.project_dir.join("tests").join("dropin_compat.spec.ts"));
    std::fs::write(
        env.project_dir.join("tests").join("visual.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('visual card baseline matches', async ({ page }) => {
  await page.goto('/visual');
  await expect(page.getByTestId('card')).toMatchScreenshot('card');
});
"#,
    )
    .unwrap();

    env.run_ok(&["test", "tests/visual.spec.ts", "-u"]);
    env.run_ok(&["test", "tests/visual.spec.ts"]);

    visual_broken.store(true, Ordering::Relaxed);
    let fail_vis = env.run_in_project(&["test", "tests/visual.spec.ts", "--reporter=agent"]);
    assert!(!fail_vis.status.success(), "expected visual diff failure when CSS regressed");
    let vis_stdout = String::from_utf8_lossy(&fail_vis.stdout);
    assert!(vis_stdout.contains("diff.webp"), "expected diff.webp path in output:\n{vis_stdout}");
    println!("[PASS P2-3] Native Rust YIQ visual regression created baseline, matched, and caught regression with diff.webp");

    // Criterion 4: Agent Failure Capsule (--reporter=agent)
    let _ = std::fs::remove_file(env.project_dir.join("tests").join("visual.spec.ts"));
    std::fs::write(
        env.project_dir.join("tests").join("agent_failure.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('surfaces HTTP 422 and console error in failure capsule', async ({ page }) => {
  await page.goto('/checkout');
  await page.getByLabel('Promo code').fill('EXPIRED');
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(page.getByTestId('order-total')).toHaveText('Total: $39.00', { timeout: 600 });
});
"#,
    )
    .unwrap();

    let fail_agent = env.run_in_project(&["test", "tests/agent_failure.spec.ts", "--reporter=agent"]);
    assert!(!fail_agent.status.success());
    let agent_out = String::from_utf8_lossy(&fail_agent.stdout);
    assert!(agent_out.contains(r#"Expected: "Total: $39.00""#), "missing Expected:\n{agent_out}");
    assert!(agent_out.contains(r#"Received: "Total: $49.00""#), "missing Received:\n{agent_out}");
    assert!(agent_out.contains("failure-som.webp"), "missing SoM frame:\n{agent_out}");
    assert!(agent_out.contains("COUPON_EXPIRED"), "missing HTTP 422 body:\n{agent_out}");
    assert!(agent_out.contains("CouponError"), "missing console.error:\n{agent_out}");
    assert!(agent_out.contains("playright test "), "missing rerun command:\n{agent_out}");
    println!("[PASS P2-4] Agent Failure Capsule delivered diff, SoM frame, HTTP 422 body, and console.error");

    // Criterion 5: Round-trip interactive session -> export-test -> playright test
    let _ = std::fs::remove_file(env.project_dir.join("tests").join("agent_failure.spec.ts"));
    env.run_ok(&["--session", "explore", "open", &format!("{base_url}/flow-checkout"), "--as", "customer", "--no-snap"]);
    env.run_ok(&["--session", "explore", "do", "fill #code \"SAVE20\"", "click \"button\"", "wait --text \"Order Confirmed\""]);
    let exported_path = env.project_dir.join("tests").join("exported.spec.ts");
    env.run_ok(&[
        "--session",
        "explore",
        "export-test",
        exported_path.to_str().unwrap(),
        "--name",
        "exported checkout flow",
    ]);
    let exported_code = std::fs::read_to_string(&exported_path).unwrap();
    assert!(exported_code.contains("import { test, expect } from '@crewkit/playright'"));
    assert!(exported_code.contains(r#"test.use({ as: "customer" })"#));
    assert!(exported_code.contains("toHaveURL"));
    env.run_ok(&["test", exported_path.to_str().unwrap()]);
    println!("[PASS P2-5] Round-trip interactive session -> export-test -> playright test passed with 0 edits");

    let node_out = env.run_in_project_with_env(
        &["test", exported_path.to_str().unwrap()],
        &[("PLAYRIGHT_JS_RUNTIME", "node")],
    );
    assert!(
        node_out.status.success(),
        "Node 26 worker fallback failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&node_out.stdout),
        String::from_utf8_lossy(&node_out.stderr)
    );
    println!("[PASS P2-NODE] Node 26 native TypeScript worker fallback passed");
}
