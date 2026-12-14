//! Dual-engine (Chromium + WebKit) E2E coverage for:
//! - Issue #35: `page.addScriptTag()` and `page.addStyleTag()` (`url`, `path`, `content`, `type`, `id`, error rejection)
//! - Issue #37: `setDefaultTimeout()` and `setDefaultNavigationTimeout()` on `Page` and `BrowserContext`
//!   (inheritance, precedence, per-call override, pre-created locators, and `0` disabling timeouts).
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
                    "/page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Tags & Timeouts</title></head><body>\
                         <div id='box'>hello</div>\
                         <p id='target'>initial</p>\
                         </body></html>",
                    ),
                    "/helper.js" => (
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        "window.__fromUrl = 'loaded-from-url'; document.getElementById('target').textContent = 'from-url';",
                    ),
                    "/module.mjs" => (
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        "const tag = 'module-ok'; window.__fromModuleUrl = tag;",
                    ),
                    "/extra.css" => (
                        "200 OK",
                        "text/css; charset=utf-8",
                        "#box { background-color: rgb(10, 20, 30); padding-left: 42px; }",
                    ),
                    "/slow" => {
                        std::thread::sleep(Duration::from_millis(900));
                        (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<!doctype html><html><head><title>Slow</title></head><body><h1>Slow Done</h1></body></html>",
                        )
                    }
                    "/medium" => {
                        std::thread::sleep(Duration::from_millis(250));
                        (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<!doctype html><html><head><title>Medium</title></head><body><h1>Medium Done</h1></body></html>",
                        )
                    }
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
        let dir = std::env::temp_dir().join(format!(
            "pr-tt-{name}-{}-{id}",
            std::process::id()
        ));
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
                .unwrap_or_else(|| {
                    panic!("no result titled {title:?} on {engine} in {report:#}")
                });
            assert_eq!(r["status"], "passed", "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(
        tests.len(),
        titles.len() * PROJECTS.len(),
        "unexpected test count in {report:#}"
    );
}

const PAGE_TAGS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
import path from 'node:path';

test('addScriptTag supports content, path, url, type=module, id, and rejects on load error', async ({ page }) => {
  await page.goto('/page');

  // 1. Inline content + id
  await page.addScriptTag({
    content: 'window.__inlineVal = 42;',
    id: 'injected-inline-script',
  });
  expect(await page.evaluate(() => (window as any).__inlineVal)).toBe(42);
  expect(await page.evaluate(() => document.getElementById('injected-inline-script')?.tagName)).toBe('SCRIPT');

  // 2. Local file path + id
  const localScript = path.resolve('fixtures/local.js');
  await page.addScriptTag({ path: localScript, id: 'injected-path-script' });
  expect(await page.evaluate(() => (window as any).__fromPath)).toBe('loaded-from-path');
  expect(await page.evaluate(() => document.getElementById('injected-path-script')?.tagName)).toBe('SCRIPT');

  // 3. External URL
  await page.addScriptTag({ url: '/helper.js', id: 'injected-url-script' });
  expect(await page.evaluate(() => (window as any).__fromUrl)).toBe('loaded-from-url');
  await expect(page.locator('#target')).toHaveText('from-url');
  expect(await page.evaluate(() => document.getElementById('injected-url-script')?.getAttribute('src'))).toBe('/helper.js');

  // 4. Module script (URL and inline)
  await page.addScriptTag({ url: '/module.mjs', type: 'module' });
  expect(await page.evaluate(() => (window as any).__fromModuleUrl)).toBe('module-ok');

  await page.addScriptTag({ content: 'const v = 99; window.__fromInlineModule = v;', type: 'module' });
  expect(await page.evaluate(() => (window as any).__fromInlineModule)).toBe(99);

  // 5. Rejects on missing URL (404)
  let loadErr = '';
  try {
    await page.addScriptTag({ url: '/does-not-exist.js' });
  } catch (e) {
    loadErr = (e as Error).message;
  }
  expect(loadErr).toContain('Loading script from /does-not-exist.js failed');

  // 6. Rejects on empty options
  let emptyErr = '';
  try {
    await page.addScriptTag({});
  } catch (e) {
    emptyErr = (e as Error).message;
  }
  expect(emptyErr).toContain('url');

  // 7. Rejects on missing local path
  let pathErr = '';
  try {
    await page.addScriptTag({ path: path.resolve('fixtures/nonexistent.js') });
  } catch (e) {
    pathErr = (e as Error).message;
  }
  expect(pathErr.length).toBeGreaterThan(0);
});

test('addStyleTag supports content, path, url, and rejects on load error', async ({ page }) => {
  await page.goto('/page');

  // 1. Inline CSS content
  await page.addStyleTag({ content: '#box { color: rgb(255, 0, 0); }' });
  expect(await page.evaluate(() => getComputedStyle(document.getElementById('box')!).color)).toBe('rgb(255, 0, 0)');

  // 2. Local CSS file path
  const localCss = path.resolve('fixtures/local.css');
  await page.addStyleTag({ path: localCss });
  expect(await page.evaluate(() => getComputedStyle(document.getElementById('box')!).fontSize)).toBe('24px');

  // 3. External stylesheet URL
  await page.addStyleTag({ url: '/extra.css' });
  expect(await page.evaluate(() => getComputedStyle(document.getElementById('box')!).backgroundColor)).toBe('rgb(10, 20, 30)');
  expect(await page.evaluate(() => getComputedStyle(document.getElementById('box')!).paddingLeft)).toBe('42px');

  // 4. Rejects on missing URL (404)
  let loadErr = '';
  try {
    await page.addStyleTag({ url: '/missing-style.css' });
  } catch (e) {
    loadErr = (e as Error).message;
  }
  expect(loadErr).toContain('Loading style from /missing-style.css failed');

  // 5. Rejects on empty options
  let emptyErr = '';
  try {
    await page.addStyleTag({});
  } catch (e) {
    emptyErr = (e as Error).message;
  }
  expect(emptyErr).toContain('url');
});
"#;

const TIMEOUTS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('page.setDefaultTimeout and setDefaultNavigationTimeout precedence and overrides', async ({ page }) => {
  await page.goto('/page');

  // Pre-created locator must pick up subsequent page.setDefaultTimeout()
  const missing = page.locator('#never-exists');
  page.setDefaultTimeout(150);

  const t0 = Date.now();
  let locErr = '';
  try {
    await missing.waitFor({ state: 'visible' });
  } catch (e) {
    locErr = (e as Error).message;
  }
  const locElapsed = Date.now() - t0;
  expect(locErr).toContain('150ms');
  expect(locElapsed).toBeLessThan(1500);

  // waitForFunction inherits page.setDefaultTimeout
  let fnErr = '';
  try {
    await page.waitForFunction(() => false);
  } catch (e) {
    fnErr = (e as Error).message;
  }
  expect(fnErr).toContain('150ms');

  // waitForEvent inherits page.setDefaultTimeout
  let evErr = '';
  try {
    await page.waitForEvent('dialog');
  } catch (e) {
    evErr = (e as Error).message;
  }
  expect(evErr).toContain('150ms');

  // Navigation (waitForURL) falls back to page.setDefaultTimeout when setDefaultNavigationTimeout is unset
  const navStart1 = Date.now();
  let navFromDefaultErr = '';
  try {
    await page.waitForURL('/never-arrives');
  } catch (e) {
    navFromDefaultErr = (e as Error).message;
  }
  expect(navFromDefaultErr.length).toBeGreaterThan(0);
  expect(Date.now() - navStart1).toBeLessThan(1500);

  // Per-call timeout overrides page.setDefaultTimeout
  await page.goto('/medium', { timeout: 3000 });
  expect(await page.title()).toBe('Medium');

  // page.setDefaultNavigationTimeout overrides page.setDefaultTimeout for navigations only
  page.setDefaultTimeout(5000);
  page.setDefaultNavigationTimeout(150);
  const navStart2 = Date.now();
  let navSpecificErr = '';
  try {
    await page.waitForURL('/never-arrives');
  } catch (e) {
    navSpecificErr = (e as Error).message;
  }
  expect(navSpecificErr.length).toBeGreaterThan(0);
  expect(Date.now() - navStart2).toBeLessThan(1500);

  // Per-call timeout overrides page.setDefaultNavigationTimeout
  await page.goto('/medium', { timeout: 3000 });
  expect(await page.title()).toBe('Medium');

  // Timeout 0 disables timeout (does not expire immediately)
  page.setDefaultTimeout(0);
  page.setDefaultNavigationTimeout(0);
  await page.goto('/medium');
  expect(await page.title()).toBe('Medium');

  // page.goto itself honors page.setDefaultNavigationTimeout
  page.setDefaultNavigationTimeout(150);
  let gotoErr = '';
  try {
    await page.goto('/slow');
  } catch (e) {
    gotoErr = (e as Error).message;
  }
  expect(gotoErr.length).toBeGreaterThan(0);
});

test('context.setDefaultTimeout and setDefaultNavigationTimeout inherit to existing and new pages with page override precedence', async ({ context, page }) => {
  await page.goto('/page');

  // Set context defaults and verify primary page inherits them
  context.setDefaultTimeout(150);

  let primaryErr = '';
  try {
    await page.waitForFunction(() => false);
  } catch (e) {
    primaryErr = (e as Error).message;
  }
  expect(primaryErr).toContain('150ms');

  // context.waitForEvent('page') respects context.setDefaultTimeout
  let ctxEvErr = '';
  try {
    await context.waitForEvent('page');
  } catch (e) {
    ctxEvErr = (e as Error).message;
  }
  expect(ctxEvErr).toContain('150ms');

  // Newly opened page inherits context.setDefaultTimeout
  const page2 = await context.newPage();
  await page2.goto('/page', { timeout: 5000 });
  let p2Err = '';
  try {
    await page2.waitForFunction(() => false);
  } catch (e) {
    p2Err = (e as Error).message;
  }
  expect(p2Err).toContain('150ms');

  // context.setDefaultNavigationTimeout overrides context.setDefaultTimeout for navigations
  context.setDefaultTimeout(5000);
  context.setDefaultNavigationTimeout(150);
  const ctxNavStart = Date.now();
  let ctxNavErr = '';
  try {
    await page2.waitForURL('/never-arrives');
  } catch (e) {
    ctxNavErr = (e as Error).message;
  }
  expect(ctxNavErr.length).toBeGreaterThan(0);
  expect(Date.now() - ctxNavStart).toBeLessThan(1500);

  // page.setDefaultTimeout overrides context.setDefaultNavigationTimeout on that page only
  page.setDefaultTimeout(3000);
  await page.goto('/medium');
  expect(await page.title()).toBe('Medium');

  // Sibling page2 still uses context.setDefaultNavigationTimeout (150ms)
  let siblingNavErr = '';
  try {
    await page2.goto('/slow');
  } catch (e) {
    siblingNavErr = (e as Error).message;
  }
  expect(siblingNavErr.length).toBeGreaterThan(0);

  await page2.close();
});
"#;

#[test]
fn page_add_script_and_style_tags_dual_engine() {
    let base = start_server();
    let env = RunnerEnv::new("tags", &base);
    env.write(
        "fixtures/local.js",
        "window.__fromPath = 'loaded-from-path';",
    );
    env.write("fixtures/local.css", "#box { font-size: 24px; }");
    env.write("tests/tags.spec.ts", PAGE_TAGS_SPEC);

    let report = env.test_json(&["tests/tags.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "addScriptTag supports content, path, url, type=module, id, and rejects on load error",
            "addStyleTag supports content, path, url, and rejects on load error",
        ],
    );
}

#[test]
fn set_default_timeouts_page_and_context_dual_engine() {
    let base = start_server();
    let env = RunnerEnv::new("timeouts", &base);
    env.write("tests/timeouts.spec.ts", TIMEOUTS_SPEC);

    let report = env.test_json(&["tests/timeouts.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "page.setDefaultTimeout and setDefaultNavigationTimeout precedence and overrides",
            "context.setDefaultTimeout and setDefaultNavigationTimeout inherit to existing and new pages with page override precedence",
        ],
    );
}
