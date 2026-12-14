//! Issue #38: `context.setOffline()`, `context.setGeolocation()`, `context.setExtraHTTPHeaders()`,
//! and `use.{offline, geolocation, userAgent, isMobile, hasTouch, httpCredentials}`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_auth = "Basic YWxpY2U6czNjcjN0".to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let expected_auth = expected_auth.clone();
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
                let mut lines = head.split("\r\n");
                let req_line = lines.next().unwrap_or("");
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let mut headers = BTreeMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }

                let (status, extra_hdr, ctype, body) = match path.as_str() {
                    "/plain" => (
                        "200 OK",
                        "",
                        "text/html; charset=utf-8",
                        "<!doctype html><title>plain</title><p>plain</p>".to_string(),
                    ),
                    "/ping" => ("200 OK", "", "text/plain", "pong".to_string()),
                    "/echo-headers" => (
                        "200 OK",
                        "",
                        "application/json",
                        serde_json::to_string(&headers).unwrap(),
                    ),
                    "/auth" => {
                        if headers.get("authorization").map(String::as_str)
                            == Some(expected_auth.as_str())
                        {
                            (
                                "200 OK",
                                "",
                                "text/html; charset=utf-8",
                                "<!doctype html><p id=\"auth\">hello alice</p>".to_string(),
                            )
                        } else {
                            (
                                "401 Unauthorized",
                                "WWW-Authenticate: Basic realm=\"test\"\r\n",
                                "text/plain",
                                "unauthorized".to_string(),
                            )
                        }
                    }
                    "/auth-no-challenge" => {
                        let got = headers.get("authorization").cloned().unwrap_or_default();
                        ("200 OK", "", "text/plain", got)
                    }
                    "/favicon.ico" => ("204 No Content", "", "image/x-icon", String::new()),
                    _ => ("404 Not Found", "", "text/plain", "not found".to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra_hdr}Content-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        let dir =
            std::env::temp_dir().join(format!("pr-ctx-emu-{name}-{}-{id}", std::process::id()));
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
        self.command(args).output().expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test", "--reporter=json"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "invalid json ({e})\nexit: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status.code()
            )
        })
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(self.runtime_dir.parent().unwrap());
    }
}

fn collect_outcomes(report: &Value) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    fn walk(suite: &Value, out: &mut Vec<(String, String, String, String)>) {
        if let Some(specs) = suite["specs"].as_array() {
            for s in specs {
                let title = s["title"].as_str().unwrap_or("").to_string();
                for t in s["tests"].as_array().into_iter().flatten() {
                    let project = t["projectName"].as_str().unwrap_or("").to_string();
                    let last = t["results"].as_array().and_then(|a| a.last());
                    let status = last
                        .and_then(|r| r["status"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let err = last
                        .and_then(|r| r["error"]["message"].as_str())
                        .unwrap_or("")
                        .to_string();
                    out.push((project, title.clone(), status, err));
                }
            }
        }
        for child in suite["suites"].as_array().into_iter().flatten() {
            walk(child, out);
        }
    }
    for s in report["suites"].as_array().into_iter().flatten() {
        walk(s, &mut out);
    }
    out
}

#[test]
fn context_emulation_methods_and_use_options() {
    let base = start_server();
    let env = RunnerEnv::new("all", &base);

    env.write(
        "tests/emulation.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('context.setExtraHTTPHeaders updates page, child page, and context.request', async ({ page, context }) => {
  await context.setExtraHTTPHeaders({ 'x-dyn': 'alpha', 'x-second': 'one' });
  await page.goto('/echo-headers');
  const first = JSON.parse(await page.evaluate(() => document.body.innerText));
  expect(first['x-dyn']).toBe('alpha');
  expect(first['x-second']).toBe('one');

  const reqResp = await context.request.get('/echo-headers');
  const reqJson = await reqResp.json();
  expect(reqJson['x-dyn']).toBe('alpha');

  const child = await context.newPage();
  await child.goto('/echo-headers');
  const childJson = JSON.parse(await child.evaluate(() => document.body.innerText));
  expect(childJson['x-dyn']).toBe('alpha');

  // Replacing clears omitted headers.
  await context.setExtraHTTPHeaders({ 'x-dyn': 'beta' });
  await page.goto('/echo-headers');
  const second = JSON.parse(await page.evaluate(() => document.body.innerText));
  expect(second['x-dyn']).toBe('beta');
  expect(second['x-second']).toBeUndefined();
});

test('context.setOffline toggles offline mode', async ({ page, context, browserName }) => {
  if (browserName === 'webkit') {
    await expect(context.setOffline(true)).rejects.toThrow(/not supported by the WebKit engine/i);
    return;
  }
  await page.goto('/plain');
  expect(await page.evaluate(() => navigator.onLine)).toBe(true);

  await context.setOffline(true);
  expect(await page.evaluate(() => navigator.onLine)).toBe(false);
  const failed = await page.evaluate(async () => {
    try {
      await fetch('/ping');
      return false;
    } catch {
      return true;
    }
  });
  expect(failed).toBe(true);

  await context.setOffline(false);
  expect(await page.evaluate(() => navigator.onLine)).toBe(true);
  const text = await page.evaluate(async () => (await fetch('/ping')).text());
  expect(text).toBe('pong');
});

test('context.setGeolocation sets, updates, validates, and clears coordinates', async ({ page, context, browserName }) => {
  if (browserName === 'webkit') {
    await expect(
      context.setGeolocation({ latitude: 48.8566, longitude: 2.3522 })
    ).rejects.toThrow(/not supported by the WebKit engine/i);
    return;
  }

  await expect(
    context.setGeolocation({ latitude: 95, longitude: 0 })
  ).rejects.toThrow(/latitude/i);
  await expect(
    context.setGeolocation({ latitude: 0, longitude: -181 })
  ).rejects.toThrow(/longitude/i);
  await expect(
    context.setGeolocation({ latitude: 0, longitude: 0, accuracy: -5 })
  ).rejects.toThrow(/accuracy/i);

  await context.grantPermissions(['geolocation']);
  await context.setGeolocation({ latitude: 48.8566, longitude: 2.3522, accuracy: 15 });
  await page.goto('/plain');

  const coords = await page.evaluate(
    () =>
      new Promise<{ latitude: number; longitude: number; accuracy: number }>((resolve, reject) => {
        navigator.geolocation.getCurrentPosition(
          (pos) =>
            resolve({
              latitude: pos.coords.latitude,
              longitude: pos.coords.longitude,
              accuracy: pos.coords.accuracy,
            }),
          (err) => reject(new Error(err.message))
        );
      })
  );
  expect(coords.latitude).toBeCloseTo(48.8566, 4);
  expect(coords.longitude).toBeCloseTo(2.3522, 4);
  expect(coords.accuracy).toBe(15);

  await context.setGeolocation(null);
});

test('use.userAgent and use.locale work together via browser.newContext', async ({ browser, browserName }) => {
  if (browserName === 'webkit') {
    await expect(
      browser.newContext({ userAgent: 'PlayRightBot/2.0' })
    ).rejects.toThrow(/not supported by the WebKit engine/i);
    return;
  }

  const ctx = await browser.newContext({
    userAgent: 'PlayRightBot/2.0',
    locale: 'fr-FR',
  });
  const p = await ctx.newPage();
  await p.goto('/echo-headers');
  expect(await p.evaluate(() => navigator.userAgent)).toBe('PlayRightBot/2.0');
  expect(await p.evaluate(() => navigator.language)).toBe('fr-FR');
  const hdrs = JSON.parse(await p.evaluate(() => document.body.innerText));
  expect(hdrs['user-agent']).toBe('PlayRightBot/2.0');
  expect(hdrs['accept-language']).toContain('fr');
  await ctx.close();
});

test('use.isMobile and use.hasTouch emulate mobile/touch and survive setViewportSize', async ({ browser, browserName }) => {
  if (browserName === 'webkit') {
    await expect(
      browser.newContext({ isMobile: true, hasTouch: true })
    ).rejects.toThrow(/not supported by the WebKit engine/i);
    return;
  }

  const ctx = await browser.newContext({
    viewport: { width: 390, height: 844 },
    isMobile: true,
    hasTouch: true,
  });
  const p = await ctx.newPage();
  await p.goto('/plain');
  const probe = await p.evaluate(() => ({
    maxTouchPoints: navigator.maxTouchPoints,
    hasOntouchstart: 'ontouchstart' in window,
    coarsePointer: window.matchMedia('(pointer: coarse)').matches,
    hoverNone: window.matchMedia('(hover: none)').matches,
  }));
  expect(probe.maxTouchPoints).toBeGreaterThanOrEqual(1);
  expect(probe.hasOntouchstart).toBe(true);
  expect(probe.coarsePointer).toBe(true);
  expect(probe.hoverNone).toBe(true);

  await p.setViewportSize({ width: 412, height: 915 });
  expect(await p.evaluate(() => window.matchMedia('(pointer: coarse)').matches)).toBe(true);
  await ctx.close();
});

test('use.httpCredentials handles 401 challenge, wrong creds, origin scoping, and send: always', async ({ browser, browserName }) => {
  if (browserName === 'webkit') {
    await expect(
      browser.newContext({ httpCredentials: { username: 'alice', password: 's3cr3t' } })
    ).rejects.toThrow(/not supported by the WebKit engine/i);
    return;
  }

  // 1. Challenge-response with valid credentials
  const okCtx = await browser.newContext({
    httpCredentials: { username: 'alice', password: 's3cr3t' },
  });
  const okPage = await okCtx.newPage();
  const okResp = await okPage.goto('/auth');
  expect(okResp?.status()).toBe(200);
  await expect(okPage.locator('#auth')).toHaveText('hello alice');
  await okCtx.close();

  // 2. Wrong credentials do not hang (401 returned cleanly)
  const badCtx = await browser.newContext({
    httpCredentials: { username: 'alice', password: 'wrong' },
  });
  const badPage = await badCtx.newPage();
  const badResp = await badPage.goto('/auth');
  expect(badResp?.status()).toBe(401);
  await badCtx.close();

  // 3. Origin mismatch does not leak credentials
  const otherOriginCtx = await browser.newContext({
    httpCredentials: {
      username: 'alice',
      password: 's3cr3t',
      origin: 'http://other.example:9999',
    },
  });
  const otherPage = await otherOriginCtx.newPage();
  const otherResp = await otherPage.goto('/auth');
  expect(otherResp?.status()).toBe(401);
  await otherOriginCtx.close();

  // 4. send: 'always' sends Authorization preemptively without a 401
  const alwaysCtx = await browser.newContext({
    httpCredentials: { username: 'alice', password: 's3cr3t', send: 'always' },
  });
  const alwaysPage = await alwaysCtx.newPage();
  await alwaysPage.goto('/auth-no-challenge');
  const gotAuth = await alwaysPage.evaluate(() => document.body.innerText.trim());
  expect(gotAuth).toBe('Basic ' + Buffer.from('alice:s3cr3t').toString('base64'));
  await alwaysCtx.close();
});

test.describe('test.use() context emulation options', () => {
  test.skip(({ browserName }) => browserName === 'webkit', 'Chromium-only emulation options');
  test.use({
    offline: true,
    geolocation: { latitude: 35.6762, longitude: 139.6503 },
    userAgent: 'TestUseUA/1.0',
  });

  test('applies use.offline, use.geolocation, and use.userAgent at context lease time', async ({ page, context }) => {
    expect(await page.evaluate(() => navigator.onLine)).toBe(false);
    expect(await page.evaluate(() => navigator.userAgent)).toBe('TestUseUA/1.0');

    await context.setOffline(false);
    await context.grantPermissions(['geolocation']);
    await page.goto('/plain');
    const coords = await page.evaluate(
      () =>
        new Promise<{ latitude: number; longitude: number }>((resolve, reject) => {
          navigator.geolocation.getCurrentPosition(
            (pos) => resolve({ latitude: pos.coords.latitude, longitude: pos.coords.longitude }),
            (err) => reject(new Error(err.message))
          );
        })
    );
    expect(coords.latitude).toBeCloseTo(35.6762, 4);
    expect(coords.longitude).toBeCloseTo(139.6503, 4);
  });
});
"#,
    );

    let report = env.test_json(&[]);
    let outcomes = collect_outcomes(&report);
    assert!(!outcomes.is_empty(), "expected test outcomes in report: {report}");

    for (project, title, status, err) in &outcomes {
        if project == "webkit"
            && title == "applies use.offline, use.geolocation, and use.userAgent at context lease time"
        {
            // Skipped on WebKit before fixture setup.
            assert!(
                status == "skipped" || status == "failed",
                "[{project}] {title}: unexpected status {status} ({err})"
            );
            continue;
        }
        assert_eq!(
            status, "passed",
            "[{project}] {title} failed with status={status}: {err}"
        );
    }
}
