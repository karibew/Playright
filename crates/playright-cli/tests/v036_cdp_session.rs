//! `browserContext.newCDPSession(page)` (issue #14): a raw Chrome DevTools Protocol session
//! attached to the page's target, with `send`, `on` / `once` / `off` and `detach`, as in
//! Playwright (Chromium only; on WebKit it rejects with a clear error).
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
                let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/plain" => ("200 OK", "text/html; charset=utf-8", "<!doctype html><title>plain</title><p>plain</p>"),
                    "/ping" => ("200 OK", "text/plain", "pong"),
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
        let dir = std::env::temp_dir().join(format!("pr-v036cdp-{name}-{}-{id}", std::process::id()));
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
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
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
        serde_json::from_str(&stdout[start..]).unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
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

/// The engines every spec runs on: WebKit exists only on macOS.
const PROJECTS: &[&str] = if cfg!(target_os = "macos") { &["chromium", "webkit"] } else { &["chromium"] };

/// Every title passed on every engine, and nothing else ran.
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
    assert_eq!(tests.len(), titles.len() * PROJECTS.len(), "unexpected test count in {report:#}");
}

const CDP_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

// The reproduction of issue #14, verbatim on Chromium.
test('context.newCDPSession', async ({ page, browserName }) => {
  await page.goto('/plain');
  if (browserName !== 'chromium') {
    let message = '';
    try { await page.context().newCDPSession(page); } catch (e) { message = String((e as Error).message); }
    expect(message).toContain('only available on Chromium');
    return;
  }
  const session = await page.context().newCDPSession(page);
  const { result } = await session.send('Runtime.evaluate', { expression: '1 + 1' });
  expect(result.value).toBe(2);
});

test('CDP events reach on, once and off listeners', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  await session.send('Network.enable');
  await session.send('Page.enable');

  // Events a command produces are delivered before the command resolves.
  const urls: string[] = [];
  const onRequest = (e: any) => urls.push(e.request.url);
  session.on('Network.requestWillBeSent', onRequest);
  let loads = 0;
  session.once('Page.loadEventFired', () => { loads++; });
  await page.goto('/plain?n=1');
  expect(urls.some((u) => u.endsWith('/plain?n=1'))).toBe(true);
  await page.goto('/plain?n=2');
  expect(urls.some((u) => u.endsWith('/plain?n=2'))).toBe(true);
  expect(loads).toBe(1);

  // Events the page produces on its own reach listeners without any command.
  const pinged = new Promise<void>((resolve) => {
    let pingId = '';
    session.on('Network.requestWillBeSent', (e: any) => {
      if (e.request.url.endsWith('/ping')) pingId = e.requestId;
    });
    session.on('Network.loadingFinished', (e: any) => {
      if (pingId && e.requestId === pingId) resolve();
    });
  });
  await page.evaluate(() => { setTimeout(() => fetch('/ping'), 100); });
  await pinged;

  // A removed listener hears nothing more.
  session.off('Network.requestWillBeSent', onRequest);
  const before = urls.length;
  await page.goto('/plain?n=3');
  expect(urls.length).toBe(before);
});

test('send reports protocol errors', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  let message = '';
  try { await session.send('Nope.notAMethod'); } catch (e) { message = String((e as Error).message); }
  expect(message).toContain('Nope.notAMethod');
  // The session is still usable after a failed call.
  const { result } = await session.send('Runtime.evaluate', { expression: 'document.title' });
  expect(result.value).toBe('plain');
});

test('detach ends the session and leaves the page working', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  await session.send('Runtime.enable');
  await session.detach();
  let message = '';
  try { await session.send('Runtime.evaluate', { expression: '1' }); } catch (e) { message = String((e as Error).message); }
  expect(message).toMatch(/detached|closed/i);
  // A second session works, and so does the page itself.
  const other = await page.context().newCDPSession(page);
  const { result } = await other.send('Runtime.evaluate', { expression: '40 + 2' });
  expect(result.value).toBe(42);
  await expect(page).toHaveTitle('plain');
});

test('an override left attached by one test', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  await session.send('Emulation.setUserAgentOverride', { userAgent: 'cdp-leak' });
  expect(await page.evaluate(() => navigator.userAgent)).toBe('cdp-leak');
});

test('does not reach the next test', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  expect(await page.evaluate(() => navigator.userAgent)).not.toBe('cdp-leak');
});
"#;

#[test]
fn test_v036_new_cdp_session() {
    let base = start_server();
    let env = RunnerEnv::new("cdp", &base);
    env.write("tests/cdp.spec.ts", CDP_SPEC);
    let report = env.test_json(&["tests/cdp.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "context.newCDPSession",
            "CDP events reach on, once and off listeners",
            "send reports protocol errors",
            "detach ends the session and leaves the page working",
            "an override left attached by one test",
            "does not reach the next test",
        ],
    );
}
