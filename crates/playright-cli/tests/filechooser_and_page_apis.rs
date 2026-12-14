//! E2E tests for issues #44 (`page.on('filechooser')` / `waitForEvent('filechooser')`) and #51
//! (`page.bringToFront()`, `page.opener()`, `page.workers()`, `context.serviceWorkers()`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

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
                let (status, ctype, body) = match path.as_str() {
                    "/upload" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<body>
  <input id="single" type="file" />
  <input id="multi" type="file" multiple />
  <button id="dynamic-btn">Dynamic Upload</button>
  <div id="out"></div>
  <script>
    const out = document.getElementById('out');
    for (const id of ['single', 'multi']) {
      document.getElementById(id).addEventListener('change', (e) => {
        const names = Array.from(e.target.files).map(f => f.name + ':' + f.type);
        out.textContent = id + '=' + names.join(',');
      });
    }
    document.getElementById('dynamic-btn').addEventListener('click', () => {
      const inp = document.createElement('input');
      inp.type = 'file';
      inp.addEventListener('change', () => {
        out.textContent = 'dynamic=' + Array.from(inp.files).map(f => f.name).join(',');
      });
      inp.click();
    });
  </script>
</body>
</html>"#,
                    ),
                    "/opener" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>Opener</title></head>
<body>
  <button id="open-popup" onclick="window.open('/popup', '_blank')">Open Popup</button>
  <button id="open-noopener" onclick="window.open('/popup', '_blank', 'noopener')">Open Noopener</button>
</body>
</html>"#,
                    ),
                    "/popup" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Popup</title></head><body><h1>Popup</h1></body></html>",
                    ),
                    "/worker-page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>Workers</title></head>
<body>
  <script>
    window.__spawnWorker = () => {
      window.__w = new Worker('/worker.js');
      return true;
    };
    window.__killWorker = () => {
      if (window.__w) {
        window.__w.terminate();
        window.__w = null;
      }
    };
  </script>
</body>
</html>"#,
                    ),
                    "/worker.js" => (
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        "self.workerGreeting = 'hello-from-worker'; self.onmessage = (e) => self.postMessage(e.data);",
                    ),
                    "/sw-page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>ServiceWorker</title></head>
<body>
  <script>
    window.__registerSW = async () => {
      const reg = await navigator.serviceWorker.register('/sw.js');
      await navigator.serviceWorker.ready;
      return reg.scope;
    };
  </script>
</body>
</html>"#,
                    ),
                    "/sw.js" => (
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        "self.swVersion = 'v1-sw'; self.addEventListener('install', () => self.skipWaiting()); self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));",
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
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
        let dir = std::env::temp_dir().join(format!("pr-fc-apis-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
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
        self.command(args).output().expect("failed to execute playright")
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

const PROJECTS: &[&str] = if cfg!(target_os = "macos") {
    &["chromium", "webkit"]
} else {
    &["chromium"]
};

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for engine in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == *engine)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {engine} in {report:#}"));
            assert_eq!(r["status"], "passed", "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(
        tests.len(),
        titles.len() * PROJECTS.len(),
        "unexpected test count in {report:#}"
    );
}

const FILECHOOSER_AND_PAGE_APIS_SPEC: &str = r#"import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { test, expect, type FileChooser } from '@crewkit/playright';

test('filechooser waitForEvent and on with paths, buffers, and dynamic input', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/upload');

  const tmpFile = path.join(os.tmpdir(), `pr-fc-${Date.now()}.txt`);
  await fs.writeFile(tmpFile, 'hello filechooser', 'utf8');
  try {
    // 1. Single file input via waitForEvent('filechooser') + disk path
    const fcPromise = page.waitForEvent('filechooser');
    await page.locator('#single').click();
    const fc = await fcPromise;
    expect(fc.page() === page).toBe(true);
    expect(fc.isMultiple()).toBe(false);
    expect(await fc.element().getAttribute('id')).toBe('single');

    // Non-multiple rejects multiple files
    let multiErr = '';
    try {
      await fc.setFiles([tmpFile, tmpFile]);
    } catch (e) {
      multiErr = String((e as Error).message);
    }
    expect(multiErr).toContain('Non-multiple file input');

    await fc.setFiles(tmpFile);
    await expect(page.locator('#out')).toContainText(`single=${path.basename(tmpFile)}`);

    // 2. Multiple file input via page.on('filechooser') + in-memory FilePayload buffers
    const seen: FileChooser[] = [];
    const listener = async (chooser: FileChooser) => {
      seen.push(chooser);
      await chooser.setFiles([
        { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('aaa') },
        { name: 'b.json', mimeType: 'application/json', buffer: Buffer.from('{}') },
      ]);
    };
    page.on('filechooser', listener);
    await page.locator('#multi').click();
    await expect(page.locator('#out')).toHaveText('multi=a.txt:text/plain,b.json:application/json');
    expect(seen.length).toBe(1);
    expect(seen[0].isMultiple()).toBe(true);
    page.off('filechooser', listener);

    // 3. Dynamically-created detached <input type="file">
    const dynPromise = page.waitForEvent('filechooser');
    await page.locator('#dynamic-btn').click();
    const dynFc = await dynPromise;
    await dynFc.setFiles({ name: 'dyn.txt', mimeType: 'text/plain', buffer: Buffer.from('dyn') });
    await expect(page.locator('#out')).toHaveText('dynamic=dyn.txt');
  } finally {
    await fs.unlink(tmpFile).catch(() => {});
  }
});

test('page.bringToFront and page.opener', async ({ page, context, browserName }) => {
  await page.goto('/opener');
  expect(await page.opener()).toBeNull();

  const second = await context.newPage();
  await second.goto('/popup');
  expect(await second.opener()).toBeNull();

  if (browserName === 'chromium') {
    await page.bringToFront();
    await second.bringToFront();
    await page.bringToFront();
  } else {
    let msg = '';
    try {
      await page.bringToFront();
    } catch (e) {
      msg = String((e as Error).message);
    }
    expect(msg).toContain('not supported');
  }
  await second.close();

  // Popup opened via window.open has opener === page
  const popupPromise = page.waitForEvent('popup');
  await page.locator('#open-popup').click();
  const popup = await popupPromise;
  expect((await popup.opener()) === page).toBe(true);
  await popup.close();

  // Popup opened with noopener has opener === null
  const noopenerPromise = page.waitForEvent('popup');
  await page.locator('#open-noopener').click();
  const noopenerPopup = await noopenerPromise;
  expect(await noopenerPopup.opener()).toBeNull();
  await noopenerPopup.close();
});

test('page.workers and context.serviceWorkers', async ({ page, context, browserName }) => {
  if (browserName !== 'chromium') {
    expect(page.workers()).toEqual([]);
    expect(context.serviceWorkers()).toEqual([]);
    return;
  }

  await page.goto('/worker-page');
  expect(page.workers()).toEqual([]);

  const workerPromise = page.waitForEvent('worker');
  await page.evaluate(() => (window as any).__spawnWorker());
  const worker = await workerPromise;
  expect(worker.url()).toContain('/worker.js');
  expect(page.workers()).toContain(worker);
  expect(await worker.evaluate(() => (self as any).workerGreeting)).toBe('hello-from-worker');
  expect(await worker.evaluate((n: number) => n * 2, 21)).toBe(42);

  const closePromise = worker.waitForEvent('close');
  await page.evaluate(() => (window as any).__killWorker());
  const closedWorker = await closePromise;
  expect(closedWorker).toBe(worker);
  expect(page.workers().length).toBe(0);

  // Service worker on context
  await page.goto('/sw-page');
  const swPromise = context.waitForEvent('serviceworker');
  await page.evaluate(() => (window as any).__registerSW());
  const sw = await swPromise;
  expect(sw.url()).toContain('/sw.js');
  expect(context.serviceWorkers()).toContain(sw);
  expect(await sw.evaluate(() => (self as any).swVersion)).toBe('v1-sw');
});
"#;

#[test]
fn filechooser_and_page_apis_end_to_end() {
    let base = start_server();
    let env = RunnerEnv::new("e2e", &base);
    env.write(
        "tests/filechooser_and_page_apis.spec.ts",
        FILECHOOSER_AND_PAGE_APIS_SPEC,
    );
    let report = env.test_json(&["tests/filechooser_and_page_apis.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "filechooser waitForEvent and on with paths, buffers, and dynamic input",
            "page.bringToFront and page.opener",
            "page.workers and context.serviceWorkers",
        ],
    );
}
