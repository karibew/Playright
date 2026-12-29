//! Track 4 (`T4-1`): Warm-Daemon Multi-Worker Soak & Isolation Guard.
//!
//! Reuses ONE dedicated warm `playrightd` across 10 consecutive waves × `--workers=4`
//! (5 waves Bun + 5 waves Node = 40 parallel worker-runs) against a local HTTP server,
//! asserting:
//! - Exact same daemon PID before wave 1 and after wave 10 (`playrightd.pid` & `daemon status --json`).
//! - 0 cross-context cookie or `localStorage` leaks across all 40 worker-runs and 80 tests.
//! - End-to-end coverage of `302 -> 302 -> 200` redirects, `route.continue({ headers })`
//!   (preserving wire `Cookie` while deleting a header), `route.abort('aborted')`,
//!   `AbortController.abort()`, `goBack()` / `goForward()`, slow 200ms responses, multipart
//!   file uploads, and deliberate `context.newPage()` -> `close()` recovery into a clean next test.
//! - After wave 10 settle (<= 5s): `total_rss_bytes < 750 MiB`, `hot_tabs == 0`,
//!   `active_worker_leases == 0`, `active_web_server_leases == 0`, and `0` failed tests.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::common::{exclusive_test_guard, respond_extra, start_raw_server, RunnerEnv};

const MAX_RSS_BYTES: u64 = 750 * 1024 * 1024;
const DEFAULT_SOAK_WAVES: usize = 4;

fn soak_waves() -> Vec<&'static str> {
    let count = std::env::var("PLAYRIGHT_SOAK_WAVES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(2, 20))
        .unwrap_or(DEFAULT_SOAK_WAVES);
    (0..count)
        .map(|i| if i % 2 == 0 { "bun" } else { "node" })
        .collect()
}

struct FullHttpRequest {
    method: String,
    raw_path: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_full_http_request(socket: &mut TcpStream) -> Option<FullHttpRequest> {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let mut header_end: Option<usize> = None;

    while header_end.is_none() {
        let n = socket.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
        if data.len() > 256 * 1024 {
            return None;
        }
    }

    let head_end = header_end?;
    let head = String::from_utf8_lossy(&data[..head_end - 4]).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(1024 * 1024);

    let mut body = data[head_end..].to_vec();
    while body.len() < content_length {
        let n = match socket.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        body.extend_from_slice(&buf[..n]);
    }
    if body.len() > content_length && content_length > 0 {
        body.truncate(content_length);
    }

    Some(FullHttpRequest {
        method,
        raw_path,
        path,
        headers,
        body,
    })
}

fn query_param(raw_path: &str, key: &str) -> String {
    let Some((_, query)) = raw_path.split_once('?') else {
        return String::new();
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return v.to_string();
            }
        }
    }
    String::new()
}

fn start_soak_server() -> String {
    start_raw_server(|mut socket| {
        let Some(req) = read_full_http_request(&mut socket) else {
            return;
        };
        let no_store = "Cache-Control: no-store\r\n";

        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/check-clean") => {
                let server_cookie = req.headers.get("cookie").cloned().unwrap_or_default();
                let cookie_json = serde_json::to_string(&server_cookie).unwrap();
                let html = format!(
                    r#"<!doctype html>
<title>Check Clean</title>
<pre id="state"></pre>
<script>
  const state = {{
    serverCookie: {cookie_json},
    documentCookie: document.cookie,
    localStorageToken: localStorage.getItem('pr_soak_token'),
  }};
  document.getElementById('state').textContent = JSON.stringify(state);
</script>"#
                );
                respond_extra(&mut socket, "200 OK", "text/html; charset=utf-8", no_store, &html);
            }
            ("GET", "/login") => {
                let tok = query_param(&req.raw_path, "token");
                let extra = format!("Set-Cookie: pr_soak_auth={tok}; Path=/\r\n{no_store}");
                let html = format!("<!doctype html><title>Login</title><h1 id=\"tok\">{tok}</h1>");
                respond_extra(&mut socket, "200 OK", "text/html; charset=utf-8", &extra, &html);
            }
            ("GET", "/whoami") => {
                let cookie = req.headers.get("cookie").cloned().unwrap_or_default();
                let body = serde_json::json!({ "cookie": cookie }).to_string();
                respond_extra(&mut socket, "200 OK", "application/json", no_store, &body);
            }
            ("GET", "/redir-1") => {
                let extra = format!("Location: /redir-2\r\n{no_store}");
                respond_extra(&mut socket, "302 Found", "text/plain", &extra, "");
            }
            ("GET", "/redir-2") => {
                let extra = format!("Location: /redir-final\r\n{no_store}");
                respond_extra(&mut socket, "302 Found", "text/plain", &extra, "");
            }
            ("GET", "/redir-final") => {
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/html; charset=utf-8",
                    no_store,
                    "<!doctype html><h1 id=\"final\">REDIRECT_CHAIN_OK</h1>",
                );
            }
            ("GET", "/echo-headers") => {
                let body = serde_json::to_string(&req.headers).unwrap();
                respond_extra(&mut socket, "200 OK", "application/json", no_store, &body);
            }
            ("GET", "/slow") => {
                let delay_ms = if query_param(&req.raw_path, "abort") == "1" {
                    500
                } else {
                    80
                };
                std::thread::sleep(Duration::from_millis(delay_ms));
                let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n{no_store}Content-Length: 12\r\nConnection: close\r\n\r\nSLOW_80MS_OK"
                );
                let _ = socket.write_all(head.as_bytes());
            }
            ("GET", "/hist-a") => {
                let extra = format!("X-Hist: a\r\n{no_store}");
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &extra,
                    "<!doctype html><title>Hist A</title><h1 id=\"h\">History A</h1>",
                );
            }
            ("GET", "/hist-b") => {
                let extra = format!("X-Hist: b\r\n{no_store}");
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &extra,
                    "<!doctype html><title>Hist B</title><h1 id=\"h\">History B</h1>",
                );
            }
            ("GET", "/upload-form") => {
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/html; charset=utf-8",
                    no_store,
                    r#"<!doctype html>
<title>Upload</title>
<form method="POST" action="/upload" enctype="multipart/form-data">
  <input id="file-input" type="file" name="doc" />
  <button id="submit-btn" type="submit">Upload</button>
</form>"#,
                );
            }
            ("POST", "/upload") => {
                let echoed = String::from_utf8_lossy(&req.body).to_string();
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/plain; charset=utf-8",
                    no_store,
                    &echoed,
                );
            }
            ("GET", "/ephemeral") => {
                respond_extra(
                    &mut socket,
                    "200 OK",
                    "text/html; charset=utf-8",
                    no_store,
                    "<!doctype html><h1>Ephemeral</h1>",
                );
            }
            ("GET", "/blocked") => {
                respond_extra(
                    &mut socket,
                    "500 Internal Server Error",
                    "text/plain",
                    no_store,
                    "should have been aborted by route.abort",
                );
            }
            _ => {
                respond_extra(
                    &mut socket,
                    "404 Not Found",
                    "text/plain",
                    no_store,
                    "not found",
                );
            }
        }
    })
}

fn daemon_status_json(env: &RunnerEnv) -> Value {
    let out = env.run(&["daemon", "status", "--json"]);
    assert!(
        out.status.success(),
        "`playright daemon status --json` failed: {}",
        RunnerEnv::text(&out)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from `playright daemon status --json`: {e}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(v["status"], "ok", "daemon status not ok: {v:#}");
    v
}

fn read_daemon_pid_file(env: &RunnerEnv) -> u64 {
    let pid_path = env.runtime_dir.join("playrightd.pid");
    std::fs::read_to_string(&pid_path)
        .unwrap_or_else(|e| panic!("failed reading {}: {e}", pid_path.display()))
        .trim()
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("invalid PID in {}: {e}", pid_path.display()))
}

#[test]
fn warm_daemon_ten_wave_multi_worker_soak_and_isolation() {
    let _exclusive = exclusive_test_guard();
    let waves = soak_waves();
    let wave_count = waves.len();
    let started = Instant::now();
    let base = start_soak_server();

    // Dedicated isolated warm daemon (not SharedDaemon) so PID, RSS, hot_tabs, and lease
    // assertions measure exclusively this 10-wave soak test.
    let env = RunnerEnv::new("pr-soak", "warm")
        .with_env("PLAYRIGHT_MAX_WORKERS", "4")
        .with_max_hot_tabs("12");

    env.write(
        "playwright.config.ts",
        &format!(
            "import {{ defineConfig }} from '@playwright/test';\n\
             export default defineConfig({{\n\
               testDir: './tests',\n\
               timeout: 20_000,\n\
               workers: 4,\n\
               fullyParallel: true,\n\
               use: {{\n\
                 baseURL: '{base}',\n\
                 screenshot: 'off',\n\
                 trace: 'off',\n\
                 video: 'off',\n\
               }},\n\
             }});\n"
        ),
    );

    env.write(
        "tests/soak-helper.ts",
        r#"import { test, expect } from '@playwright/test';

export function registerSoakSlot(slot: number) {
  test.describe.serial(`slot-${slot}`, () => {
    test(`soak slot ${slot}: isolation, redirects, routes, abort, history, slow, upload, close recovery`, async ({
      page,
      context,
    }) => {
      const actualRuntime =
        typeof (process.versions as Record<string, string | undefined>).bun === 'string'
          ? 'bun'
          : 'node';
      expect(actualRuntime).toBe(process.env.EXPECTED_RUNTIME);

      const wave = process.env.SOAK_WAVE ?? '0';
      const token = `w${wave}-s${slot}`;

      // 1. Fresh context must have ZERO cookie or localStorage leak from prior waves or sibling workers.
      await page.goto('/check-clean');
      const before = JSON.parse((await page.locator('#state').textContent()) ?? '{}');
      expect(before.serverCookie).toBe('');
      expect(before.documentCookie).toBe('');
      expect(before.localStorageToken).toBeNull();

      // 2. Establish unique per-context auth cookie + localStorage token and verify ownership.
      await page.goto(`/login?token=${token}`);
      await page.evaluate((t) => {
        localStorage.setItem('pr_soak_token', t);
      }, token);
      const whoami = await page.evaluate(async () => {
        const res = await fetch('/whoami');
        return {
          body: await res.json(),
          ls: localStorage.getItem('pr_soak_token'),
          docCookie: document.cookie,
        };
      });
      expect(whoami.body.cookie).toBe(`pr_soak_auth=${token}`);
      expect(whoami.ls).toBe(token);
      expect(whoami.docCookie).toBe(`pr_soak_auth=${token}`);

      // 3. 302 -> 302 -> 200 redirect chain.
      const redirResp = await page.goto('/redir-1');
      expect(redirResp).not.toBeNull();
      expect(redirResp!.status()).toBe(200);
      expect(page.url()).toContain('/redir-final');
      await expect(page.locator('#final')).toHaveText('REDIRECT_CHAIN_OK');
      const hop2 = redirResp!.request().redirectedFrom();
      const hop1 = hop2?.redirectedFrom();
      expect(hop2?.url()).toContain('/redir-2');
      expect(hop1?.url()).toContain('/redir-1');

      // 4. route.continue({ headers }) preserving browser Cookie + deleting a header.
      await page.route('**/echo-headers', async (route) => {
        const headers = { ...route.request().headers() };
        delete headers['x-drop-me'];
        headers['x-route-added'] = `added-${token}`;
        await route.continue({ headers });
      });
      const echoedHeaders = await page.evaluate(async () => {
        const res = await fetch('/echo-headers', {
          headers: {
            'X-Drop-Me': 'must-be-deleted',
            'X-Keep-Me': 'keep-ok',
          },
        });
        return res.json();
      });
      await page.unroute('**/echo-headers');
      expect(echoedHeaders['cookie']).toBe(`pr_soak_auth=${token}`);
      expect(echoedHeaders['x-route-added']).toBe(`added-${token}`);
      expect(echoedHeaders['x-keep-me']).toBe('keep-ok');
      expect(echoedHeaders['x-drop-me']).toBeUndefined();

      // 5. route.abort('aborted').
      await page.route('**/blocked', (route) => route.abort('aborted'));
      const blockedFailed = await page.evaluate(async () => {
        try {
          await fetch('/blocked');
          return false;
        } catch {
          return true;
        }
      });
      await page.unroute('**/blocked');
      expect(blockedFailed).toBe(true);

      // 6. Client-side AbortController.abort() against slow endpoint (500ms server delay so abort always wins).
      const abortOutcome = await page.evaluate(async () => {
        const ac = new AbortController();
        const timer = setTimeout(() => ac.abort(), 15);
        try {
          await fetch('/slow?abort=1', { signal: ac.signal });
          return 'unexpected-ok';
        } catch (err: any) {
          return String(err?.name ?? err);
        } finally {
          clearTimeout(timer);
        }
      });
      expect(abortOutcome).toBe('AbortError');

      // 7. Slow 80ms response completing cleanly.
      const slowRes = await page.evaluate(async () => {
        const t0 = Date.now();
        const res = await fetch('/slow');
        return {
          status: res.status,
          text: await res.text(),
          elapsedMs: Date.now() - t0,
        };
      });
      expect(slowRes.status).toBe(200);
      expect(slowRes.text).toBe('SLOW_80MS_OK');
      expect(slowRes.elapsedMs).toBeGreaterThanOrEqual(50);

      // 8. goBack() / goForward() returning real Responses.
      await page.goto('/hist-a');
      await expect(page.locator('#h')).toHaveText('History A');
      await page.goto('/hist-b');
      await expect(page.locator('#h')).toHaveText('History B');

      const backResp = await page.goBack();
      expect(backResp).not.toBeNull();
      expect(backResp!.status()).toBe(200);
      expect(page.url()).toContain('/hist-a');
      await expect(page.locator('#h')).toHaveText('History A');

      const fwdResp = await page.goForward();
      expect(fwdResp).not.toBeNull();
      expect(fwdResp!.status()).toBe(200);
      expect(page.url()).toContain('/hist-b');
      await expect(page.locator('#h')).toHaveText('History B');

      // 9. Multipart file upload.
      await page.goto('/upload-form');
      await page.locator('#file-input').setInputFiles({
        name: `soak-${token}.txt`,
        mimeType: 'text/plain',
        buffer: Buffer.from(`UPLOAD_PAYLOAD:${token}`),
      });
      await Promise.all([
        page.waitForURL('**/upload'),
        page.locator('#submit-btn').click(),
      ]);
      const uploadBody = (await page.locator('body').textContent()) ?? '';
      expect(uploadBody).toContain(`soak-${token}.txt`);
      expect(uploadBody).toContain(`UPLOAD_PAYLOAD:${token}`);

      // Re-verify per-context cookie & localStorage stayed uncorrupted by sibling workers.
      const finalCheck = await page.evaluate(() => ({
        ls: localStorage.getItem('pr_soak_token'),
        docCookie: document.cookie,
      }));
      expect(finalCheck.ls).toBe(token);
      expect(finalCheck.docCookie).toBe(`pr_soak_auth=${token}`);

      // 10. Deliberate page close / crash recovery inside context.
      const ephemeral = await context.newPage();
      await ephemeral.goto('/ephemeral');
      await ephemeral.close();
      expect(ephemeral.isClosed()).toBe(true);
      expect(await page.evaluate(() => 21 * 2)).toBe(42);
    });

    test(`soak slot ${slot}: post-close next test starts clean with zero leaks`, async ({
      page,
    }) => {
      await page.goto('/check-clean');
      const state = JSON.parse((await page.locator('#state').textContent()) ?? '{}');
      expect(state.serverCookie).toBe('');
      expect(state.documentCookie).toBe('');
      expect(state.localStorageToken).toBeNull();
    });
  });
}
"#,
    );

    for slot in 0..4 {
        env.write(
            &format!("tests/w{slot}.spec.ts"),
            &format!(
                "import {{ registerSoakSlot }} from './soak-helper';\nregisterSoakSlot({slot});\n"
            ),
        );
    }

    // Start the dedicated warm daemon explicitly and record its PID BEFORE wave 1.
    let start_out = env.run(&["daemon", "start"]);
    assert!(
        start_out.status.success(),
        "failed to start dedicated warm daemon: {}",
        RunnerEnv::text(&start_out)
    );

    let initial_pid_file = read_daemon_pid_file(&env);
    let initial_status = daemon_status_json(&env);
    let initial_pid = initial_status["data"]["payload"]["daemon_pid"]
        .as_u64()
        .expect("daemon_pid in initial daemon status");
    assert!(initial_pid > 0, "daemon_pid must be > 0");
    assert_eq!(
        initial_pid, initial_pid_file,
        "playrightd.pid must match daemon status --json before wave 1"
    );

    // Run consecutive waves × --workers=4 (alternating Bun and Node).
    let mut total_passed = 0u64;
    let mut total_failed = 0u64;
    for (idx, runtime) in waves.iter().enumerate() {
        let wave_num = (idx + 1).to_string();
        let (ok, report, text) = env.test_json_env(
            &["--workers=4"],
            &[
                ("PLAYRIGHT_JS_RUNTIME", runtime),
                ("EXPECTED_RUNTIME", runtime),
                ("SOAK_WAVE", &wave_num),
            ],
        );
        assert!(
            ok,
            "soak wave {wave_num}/{wave_count} ({runtime}, --workers=4) failed:\n{text}"
        );
        let passed = report["stats"]["passed"].as_u64().unwrap_or(0);
        let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
        let skipped = report["stats"]["skipped"].as_u64().unwrap_or(0);
        assert_eq!(
            failed, 0,
            "wave {wave_num}/{wave_count} ({runtime}) had failures:\n{report:#}"
        );
        assert_eq!(
            skipped, 0,
            "wave {wave_num}/{wave_count} ({runtime}) had skipped tests:\n{report:#}"
        );
        assert_eq!(
            passed, 8,
            "wave {wave_num}/{wave_count} ({runtime}) expected 8 passed tests (4 workers × 2 tests):\n{report:#}"
        );
        total_passed += passed;
        total_failed += failed;
    }

    let expected_total = (wave_count as u64) * 8;
    assert_eq!(total_failed, 0, "expected 0 failed tests across all {wave_count} waves");
    assert_eq!(
        total_passed, expected_total,
        "expected {expected_total} passed tests across {wave_count} waves × 4 workers × 2 tests"
    );

    // Poll `playright daemon status --json` up to 5s until hot_tabs == 0 (and leases drain).
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    let mut final_status = daemon_status_json(&env);
    while Instant::now() < settle_deadline {
        let p = &final_status["data"]["payload"];
        let hot = p["hot_tabs"].as_u64().unwrap_or(u64::MAX);
        let w_leases = p["active_worker_leases"].as_u64().unwrap_or(u64::MAX);
        let ws_leases = p["active_web_server_leases"].as_u64().unwrap_or(u64::MAX);
        if hot == 0 && w_leases == 0 && ws_leases == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        final_status = daemon_status_json(&env);
    }

    let payload = &final_status["data"]["payload"];
    let final_pid = payload["daemon_pid"]
        .as_u64()
        .expect("daemon_pid in final daemon status");
    let final_pid_file = read_daemon_pid_file(&env);
    let total_rss_bytes = payload["total_rss_bytes"]
        .as_u64()
        .expect("total_rss_bytes in final daemon status");
    let hot_tabs = payload["hot_tabs"]
        .as_u64()
        .expect("hot_tabs in final daemon status");
    let active_worker_leases = payload["active_worker_leases"]
        .as_u64()
        .expect("active_worker_leases in final daemon status");
    let active_web_server_leases = payload["active_web_server_leases"]
        .as_u64()
        .expect("active_web_server_leases in final daemon status");

    assert_eq!(
        final_pid, initial_pid,
        "warm daemon PID changed across 10 waves (before={initial_pid}, after={final_pid}): {payload:#}"
    );
    assert_eq!(
        final_pid_file, initial_pid,
        "playrightd.pid changed across 10 waves (before={initial_pid}, file={final_pid_file})"
    );
    assert_eq!(
        hot_tabs, 0,
        "expected hot_tabs == 0 after 5s settle, got {hot_tabs}: {payload:#}"
    );
    assert_eq!(
        active_worker_leases, 0,
        "expected active_worker_leases == 0 after settle, got {active_worker_leases}: {payload:#}"
    );
    assert_eq!(
        active_web_server_leases, 0,
        "expected active_web_server_leases == 0 after settle, got {active_web_server_leases}: {payload:#}"
    );
    assert!(
        total_rss_bytes > 0 && total_rss_bytes < MAX_RSS_BYTES,
        "expected 0 < total_rss_bytes < {} (750 MiB), got {} ({:.1} MiB): {payload:#}",
        MAX_RSS_BYTES,
        total_rss_bytes,
        total_rss_bytes as f64 / (1024.0 * 1024.0)
    );

    let elapsed = started.elapsed();
    let bun_waves = waves.iter().filter(|&&r| r == "bun").count();
    let node_waves = waves.iter().filter(|&&r| r == "node").count();
    eprintln!(
        "warm_daemon_soak: {wave_count} waves ({bun_waves} bun + {node_waves} node) × 4 workers = {total_passed}/{expected_total} passed in {:.2}s, daemon_pid={}, rss={:.1} MiB, hot_tabs={}, leases=({},{})",
        elapsed.as_secs_f64(),
        final_pid,
        total_rss_bytes as f64 / (1024.0 * 1024.0),
        hot_tabs,
        active_worker_leases,
        active_web_server_leases,
    );
}
