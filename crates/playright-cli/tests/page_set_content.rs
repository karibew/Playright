//! `page.setContent(html, { timeout?, waitUntil? })` (issue #33): dual-engine E2E tests
//! covering Chromium and (on macOS) WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

// Minimal valid 1x1 red PNG (67 bytes).
const PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
    0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
    0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
    0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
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
                let head = String::from_utf8_lossy(&data).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();

                let (status, ctype, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/base" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Base</title></head><body><p>Base page</p></body></html>".to_vec(),
                    ),
                    "/style.css" => (
                        "200 OK",
                        "text/css; charset=utf-8",
                        b".themed { color: rgb(12, 34, 56); background-color: rgb(250, 240, 230); }".to_vec(),
                    ),
                    "/ext.js" => (
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        b"window.__extLoaded = 'from-external-script';".to_vec(),
                    ),
                    "/pixel.png" => ("200 OK", "image/png", PIXEL_PNG.to_vec()),
                    "/delayed-pixel.png" => {
                        std::thread::sleep(Duration::from_millis(250));
                        ("200 OK", "image/png", PIXEL_PNG.to_vec())
                    }
                    "/slow-pixel.png" => {
                        std::thread::sleep(Duration::from_millis(2000));
                        ("200 OK", "image/png", PIXEL_PNG.to_vec())
                    }
                    "/hang-pixel.png" => {
                        std::thread::sleep(Duration::from_millis(5000));
                        ("200 OK", "image/png", PIXEL_PNG.to_vec())
                    }
                    "/api/ping" => {
                        std::thread::sleep(Duration::from_millis(120));
                        ("200 OK", "application/json", br#"{"ok":true}"#.to_vec())
                    }
                    "/favicon.ico" => ("204 No Content", "image/x-icon", Vec::new()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(&body);
            });
        }
    });
    format!("http://{addr}")
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pr-set-content-{name}-{}-{id}", std::process::id()));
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
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
                projects = PROJECTS
                    .iter()
                    .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
                    .collect::<String>()
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "6")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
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
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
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
        let _ = self.command(&["daemon", "stop"]).output();
        if let Some(root) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn assert_all_passed(report: &Value, expected_min: usize) {
    let passed = report["stats"]["passed"].as_u64().unwrap_or(0) as usize;
    let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
    assert_eq!(failed, 0, "expected 0 failures, report:\n{report:#}");
    assert!(
        passed >= expected_min,
        "expected >= {expected_min} passed, got {passed}, report:\n{report:#}"
    );
}

#[test]
fn set_content_dual_engine_e2e() {
    let base = start_server();
    let env = RunnerEnv::new("e2e", &base);

    env.write(
        "tests/set_content.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';

const BASE = '{base}';

test('basic HTML, title, content(), URL preservation, and replacement', async ({{ page }}) => {{
  await page.setContent('<!doctype html><html><head><title>First Doc</title></head><body><h1 id="heading">Hello SetContent</h1><p class="sub">Body text</p></body></html>');

  await expect(page.locator('#heading')).toHaveText('Hello SetContent');
  await expect(page.locator('.sub')).toHaveText('Body text');
  expect(await page.title()).toBe('First Doc');
  expect(await page.content()).toContain('Hello SetContent');
  expect(page.url()).toBe('about:blank');

  // Calling setContent again replaces the document cleanly.
  await page.setContent('<!doctype html><html><head><title>Second Doc</title></head><body><main>Replaced</main></body></html>');
  await expect(page.locator('main')).toHaveText('Replaced');
  expect(await page.locator('#heading').count()).toBe(0);
  expect(await page.title()).toBe('Second Doc');
}});

test('inline scripts, DOMContentLoaded, and load waitUntil semantics', async ({{ page }}) => {{
  await page.setContent(`<!doctype html>
    <html>
      <head><title>Lifecycle</title></head>
      <body>
        <div id="log"></div>
        <img id="pic" src="${{BASE}}/delayed-pixel.png" />
        <script>
          window.__events = ['inline'];
          document.addEventListener('DOMContentLoaded', () => {{
            window.__events.push('dcl');
          }});
          window.addEventListener('load', () => {{
            window.__events.push('load');
          }});
          document.getElementById('log').textContent = 'script-ran';
        </script>
      </body>
    </html>`, {{ waitUntil: 'load' }});

  await expect(page.locator('#log')).toHaveText('script-ran');
  const info = await page.evaluate(() => {{
    const img = document.getElementById('pic') as HTMLImageElement;
    return {{
      events: (window as any).__events,
      complete: img.complete,
      naturalWidth: img.naturalWidth,
      readyState: document.readyState,
    }};
  }});
  expect(info.events).toEqual(['inline', 'dcl', 'load']);
  expect(info.complete).toBe(true);
  expect(info.naturalWidth).toBe(1);
  expect(info.readyState).toBe('complete');
}});

test('waitUntil domcontentloaded and commit return before slow subresources', async ({{ page }}) => {{
  const t0 = Date.now();
  await page.setContent(`<!doctype html>
    <html>
      <body>
        <span id="dcl-flag">pending</span>
        <img src="${{BASE}}/slow-pixel.png" />
        <script>
          document.addEventListener('DOMContentLoaded', () => {{
            document.getElementById('dcl-flag').textContent = 'dcl-ready';
          }});
        </script>
      </body>
    </html>`, {{ waitUntil: 'domcontentloaded', timeout: 5000 }});
  const elapsed = Date.now() - t0;

  await expect(page.locator('#dcl-flag')).toHaveText('dcl-ready');
  // The image takes 2000ms; domcontentloaded must resolve well before that.
  expect(elapsed).toBeLessThan(1500);

  const t1 = Date.now();
  await page.setContent(`<!doctype html>
    <html>
      <body>
        <p id="committed">ok</p>
        <img src="${{BASE}}/slow-pixel.png" />
      </body>
    </html>`, {{ waitUntil: 'commit', timeout: 5000 }});
  const commitElapsed = Date.now() - t1;
  await expect(page.locator('#committed')).toHaveText('ok');
  expect(commitElapsed).toBeLessThan(1500);
}});

test('timeout rejects when load event does not fire in time', async ({{ page }}) => {{
  const t0 = Date.now();
  let caught: Error | null = null;
  try {{
    await page.setContent(
      `<!doctype html><html><body><img src="${{BASE}}/hang-pixel.png" /></body></html>`,
      {{ waitUntil: 'load', timeout: 350 }}
    );
  }} catch (err) {{
    caught = err as Error;
  }}
  const elapsed = Date.now() - t0;
  expect(caught).not.toBeNull();
  expect(caught!.message.toLowerCase()).toContain('timed out');
  // Must fail promptly rather than waiting for the 5000ms image.
  expect(elapsed).toBeLessThan(2500);
}});

test('CSS stylesheets, images, external scripts, and URL preservation after goto', async ({{ page }}) => {{
  await page.goto('/base');
  const urlBefore = page.url();
  expect(urlBefore).toContain('/base');

  await page.setContent(`<!doctype html>
    <html>
      <head>
        <link rel="stylesheet" href="${{BASE}}/style.css" />
        <style>.inline-styled {{ font-size: 24px; }}</style>
        <script src="${{BASE}}/ext.js"></script>
      </head>
      <body>
        <div id="styled" class="themed inline-styled">Styled</div>
        <img id="img" src="${{BASE}}/pixel.png" />
      </body>
    </html>`);

  expect(page.url()).toBe(urlBefore);

  const checks = await page.evaluate(() => {{
    const el = document.getElementById('styled')!;
    const cs = getComputedStyle(el);
    const img = document.getElementById('img') as HTMLImageElement;
    return {{
      color: cs.color,
      bg: cs.backgroundColor,
      fontSize: cs.fontSize,
      imgComplete: img.complete,
      imgWidth: img.naturalWidth,
      extLoaded: (window as any).__extLoaded,
    }};
  }});
  expect(checks.color).toBe('rgb(12, 34, 56)');
  expect(checks.bg).toBe('rgb(250, 240, 230)');
  expect(checks.fontSize).toBe('24px');
  expect(checks.imgComplete).toBe(true);
  expect(checks.imgWidth).toBe(1);
  expect(checks.extLoaded).toBe('from-external-script');
}});

test('waitUntil networkidle waits for async fetch triggered by inline script', async ({{ page }}) => {{
  await page.goto('/base');
  await page.setContent(`<!doctype html>
    <html>
      <body>
        <div id="status">loading</div>
        <script>
          fetch('${{BASE}}/api/ping')
            .then(r => r.json())
            .then(d => {{ document.getElementById('status').textContent = d.ok ? 'fetched' : 'bad'; }});
        </script>
      </body>
    </html>`, {{ waitUntil: 'networkidle' }});

  await expect(page.locator('#status')).toHaveText('fetched');
}});
"#
        ),
    );

    let report = env.test_json(&[]);
    assert_all_passed(&report, 6 * PROJECTS.len());
}
