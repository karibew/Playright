//! WebKit native network layer integration tests (issue #77):
//! verifies `WKWebsiteDataStore.proxyConfigurations` intercepts non-fetch/XHR resource types
//! (images, stylesheets, scripts, `<form>` POST, `navigator.sendBeacon`), injects
//! `extraHTTPHeaders` below JS, emits non-duplicated network telemetry, and supports offline mode.
//!
//! Run with `--test-threads=1` on macOS 14+.
#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::{Arc, Mutex};

use serde_json::Value;

#[derive(Default)]
struct ServerLog {
    requests: Vec<(String, String, BTreeMap<String, String>, String)>,
}

const ASSETS_PAGE: &str = r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="/style.css">
</head>
<body>
  <div id="styled">hello</div>
  <img id="logo" src="/logo.png" alt="logo">
  <div id="script-out">unloaded</div>
  <script src="/app.js"></script>
</body>
</html>"#;

const FORM_BEACON_PAGE: &str = r#"<!doctype html>
<html>
<body>
  <form id="f" method="POST" action="/form-submit">
    <input name="item" value="widget">
    <button id="submit" type="submit">Send</button>
  </form>
  <button id="beacon" onclick="navigator.sendBeacon('/beacon', 'ping=1')">Beacon</button>
</body>
</html>"#;

fn start_server() -> (String, Arc<Mutex<ServerLog>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Arc::new(Mutex::new(ServerLog::default()));
    let log_bg = Arc::clone(&log);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let log_req = Arc::clone(&log_bg);
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                let header_end = loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&data[..header_end]).to_string();
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let mut first_parts = first.split_whitespace();
                let method = first_parts.next().unwrap_or("GET").to_string();
                let path = first_parts.next().unwrap_or("/").to_string();

                let mut headers = BTreeMap::new();
                let mut content_len = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_string();
                        if kl == "content-length" {
                            content_len = val.parse::<usize>().unwrap_or(0);
                        }
                        headers.insert(kl, val);
                    }
                }
                while data.len() < header_end + content_len {
                    let Ok(n) = socket.read(&mut buf) else { break };
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                }
                let body_bytes = &data[header_end..data.len().min(header_end + content_len)];
                let body_str = String::from_utf8_lossy(body_bytes).to_string();

                if let Ok(mut g) = log_req.lock() {
                    g.requests
                        .push((method.clone(), path.clone(), headers.clone(), body_str.clone()));
                }

                let (status, ctype, resp_body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/assets" => ("200 OK", "text/html; charset=utf-8", ASSETS_PAGE.as_bytes().to_vec()),
                    "/style.css" => (
                        "200 OK",
                        "text/css",
                        b"#styled { color: rgb(1, 2, 3); }".to_vec(),
                    ),
                    "/app.js" => (
                        "200 OK",
                        "application/javascript",
                        b"document.getElementById('script-out').textContent = 'server-js';".to_vec(),
                    ),
                    "/logo.png" => (
                        "200 OK",
                        "image/png",
                        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
                    ),
                    "/form" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        FORM_BEACON_PAGE.as_bytes().to_vec(),
                    ),
                    "/form-submit" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!("<div id='result'>submitted:{body_str}</div>").into_bytes(),
                    ),
                    "/beacon" => ("204 No Content", "text/plain", Vec::new()),
                    "/api/ping" => (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&serde_json::json!({
                            "x_ctx": headers.get("x-ctx-token").cloned().unwrap_or_default(),
                            "ok": true,
                        }))
                        .unwrap(),
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", Vec::new()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let head_out = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = socket.write_all(head_out.as_bytes());
                let _ = socket.write_all(&resp_body);
            });
        }
    });

    // RFC 6761 `*.localhost` resolves to 127.0.0.1 locally while still routing through
    // macOS `WKWebsiteDataStore.proxyConfigurations` (which hard-bypasses bare `127.0.0.1`).
    (format!("http://playright-test.localhost:{}", addr.port()), log)
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str, base: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pr-wknet-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ engine: 'webkit', baseURL: '{base}', extraHTTPHeaders: {{ 'x-ctx-token': 'secret-wk-77' }} }},\n}});\n"
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd.output().expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('routes image, stylesheet, and script requests natively on WebKit', async ({ page }) => {
  const seen: Array<{ url: string; type: string; hdr: string | undefined }> = [];

  await page.route('**/style.css', async (route) => {
    seen.push({
      url: route.request().url(),
      type: route.request().resourceType(),
      hdr: route.request().headers()['x-ctx-token'],
    });
    await route.fulfill({
      status: 200,
      contentType: 'text/css',
      body: '#styled { color: rgb(255, 0, 0); }',
    });
  });

  await page.route('**/app.js', async (route) => {
    seen.push({
      url: route.request().url(),
      type: route.request().resourceType(),
      hdr: route.request().headers()['x-ctx-token'],
    });
    await route.fulfill({
      status: 200,
      contentType: 'application/javascript',
      body: "document.getElementById('script-out').textContent = 'routed-js';",
    });
  });

  await page.route('**/logo.png', async (route) => {
    seen.push({
      url: route.request().url(),
      type: route.request().resourceType(),
      hdr: route.request().headers()['x-ctx-token'],
    });
    await route.abort();
  });

  await page.goto('/assets');
  await expect(page.locator('#script-out')).toHaveText('routed-js');
  const color = await page.locator('#styled').evaluate((el) => getComputedStyle(el).color);
  expect(color).toBe('rgb(255, 0, 0)');

  expect([...new Set(seen.map((s) => s.type))].sort()).toEqual(['image', 'script', 'stylesheet']);
  for (const item of seen) {
    expect(item.hdr).toBe('secret-wk-77');
  }
});

test('routes form POST and sendBeacon with extraHTTPHeaders and postData', async ({ page }) => {
  const beacons: Array<{ body: string | null; hdr: string | undefined }> = [];
  const forms: Array<{ body: string | null; hdr: string | undefined }> = [];

  await page.route('**/beacon', async (route) => {
    beacons.push({
      body: route.request().postData(),
      hdr: route.request().headers()['x-ctx-token'],
    });
    await route.fulfill({ status: 204, body: '' });
  });

  await page.route('**/form-submit', async (route) => {
    forms.push({
      body: route.request().postData(),
      hdr: route.request().headers()['x-ctx-token'],
    });
    await route.continue();
  });

  await page.goto('/form');
  await page.locator('#beacon').click();
  await expect.poll(() => beacons.length).toBe(1);
  expect(beacons[0].body).toBe('ping=1');
  expect(beacons[0].hdr).toBe('secret-wk-77');

  await page.locator('#submit').click();
  await expect(page.locator('#result')).toHaveText('submitted:item=widget');
  expect(forms).toHaveLength(1);
  expect(forms[0].body).toContain('item=widget');
  expect(forms[0].hdr).toBe('secret-wk-77');
});

test('emits non-duplicated network events and honors extraHTTPHeaders and offline mode', async ({ page, context }) => {
  const reqUrls: string[] = [];
  const respUrls: string[] = [];
  page.on('request', (req) => {
    if (req.url().includes('/api/ping')) reqUrls.push(req.url());
  });
  page.on('response', (res) => {
    if (res.url().includes('/api/ping')) respUrls.push(res.url());
  });

  await page.goto('/form');
  const data = await page.evaluate(async () => {
    const r = await fetch('/api/ping');
    return r.json();
  });
  expect(data).toEqual({ x_ctx: 'secret-wk-77', ok: true });
  expect(reqUrls).toHaveLength(1);
  expect(respUrls).toHaveLength(1);

  await context.setOffline(true);
  const failed = await page.evaluate(async () => {
    try {
      await fetch('/api/ping');
      return false;
    } catch {
      return true;
    }
  });
  expect(failed).toBe(true);
  await context.setOffline(false);
});
"#;

#[test]
fn test_webkit_native_network_layer() {
    let (base, log) = start_server();
    let env = RunnerEnv::new("native-net", &base);
    env.write("tests/webkit-native-network.spec.ts", SPEC);
    let report = env.test_json(&["tests/webkit-native-network.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    for title in [
        "routes image, stylesheet, and script requests natively on WebKit",
        "routes form POST and sendBeacon with extraHTTPHeaders and postData",
        "emits non-duplicated network events and honors extraHTTPHeaders and offline mode",
    ] {
        let r = tests
            .iter()
            .find(|t| t["title"] == title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(tests.len(), 3, "unexpected test count in {report:#}");

    let recorded = log.lock().unwrap();
    let assets_doc = recorded
        .requests
        .iter()
        .find(|(_, path, _, _)| path == "/assets")
        .expect("server received /assets document request");
    assert_eq!(
        assets_doc.2.get("x-ctx-token").map(String::as_str),
        Some("secret-wk-77")
    );
}
