//! `page.waitForFunction(fn, arg?, { polling?, timeout? })` (issue #34):
//! Dual-engine (Chromium + WebKit) E2E coverage for polling modes, JSHandle return values,
//! arguments, string expressions, async predicates, DOM/unserializable return values,
//! error propagation, timeout behavior, concurrent actions, and navigation survival.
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
                    "/start" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Start</title></head><body>\
                         <button id='inc' onclick='window.__clicks = (window.__clicks || 0) + 1'>Inc</button>\
                         <a id='go-second' href='/second'>Go Second</a>\
                         <script>\
                           window.__stage = 'start';\
                           window.__ready = false;\
                           window.__count = 0;\
                           window.__payload = null;\
                           setTimeout(() => { window.__ready = true; window.__count = 5; window.__payload = { ok: true, count: 5 }; }, 120);\
                           setTimeout(() => { const d = document.createElement('div'); d.id = 'late-el'; d.textContent = 'arrived'; document.body.appendChild(d); }, 120);\
                         </script>\
                         </body></html>",
                    ),
                    "/redirect" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Redirecting</title></head><body>\
                         <script>\
                           window.__stage = 'redirect';\
                           setTimeout(() => { window.location.href = '/second'; }, 100);\
                         </script>\
                         </body></html>",
                    ),
                    "/second" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Second</title></head><body>\
                         <h1>Second Page</h1>\
                         <script>\
                           window.__stage = 'loading';\
                           setTimeout(() => { window.__stage = 'second-ready'; }, 80);\
                         </script>\
                         </body></html>",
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
        let dir = std::env::temp_dir().join(format!("pr-waitfn-{name}-{}-{id}", std::process::id()));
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
    assert_eq!(tests.len(), titles.len() * PROJECTS.len(), "unexpected test count in {report:#}");
}

const WAIT_FN_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('waitForFunction resolves immediate, delayed, arg, string, and async predicates with JSHandle', async ({ page }) => {
  await page.goto('/start');

  // Immediate truthy primitive
  const imm = await page.waitForFunction(() => 42);
  expect(await imm.jsonValue()).toBe(42);
  expect(imm.asElement()).toBeNull();
  expect(await imm.evaluate((v, add) => v + add, 8)).toBe(50);
  await imm.dispose();
  let disposedErr = '';
  try {
    await imm.jsonValue();
  } catch (e) {
    disposedErr = String((e as Error).message);
  }
  expect(disposedErr).toContain('disposed');

  // Delayed object payload + getProperty / getProperties
  const objHandle = await page.waitForFunction(() => (window as any).__payload);
  expect(await objHandle.jsonValue()).toEqual({ ok: true, count: 5 });
  const countProp = await objHandle.getProperty('count');
  expect(await countProp.jsonValue()).toBe(5);
  const props = await objHandle.getProperties();
  expect(await props.get('ok')?.jsonValue()).toBe(true);

  // Argument passing
  const withArg = await page.waitForFunction(
    ({ min, label }) => ((window as any).__count >= min ? `${label}:${(window as any).__count}` : false),
    { min: 5, label: 'hits' }
  );
  expect(await withArg.jsonValue()).toBe('hits:5');

  // String expression (with and without arg)
  const strNoArg = await page.waitForFunction('window.__ready === true');
  expect(await strNoArg.jsonValue()).toBe(true);
  const strWithArg = await page.waitForFunction('(n) => window.__count === n', 5);
  expect(await strWithArg.jsonValue()).toBe(true);

  // Async predicate
  const asyncRes = await page.waitForFunction(async () => {
    await new Promise((r) => setTimeout(r, 15));
    return (window as any).__ready ? 'async-ok' : null;
  });
  expect(await asyncRes.jsonValue()).toBe('async-ok');
});

test('waitForFunction handles DOM elements and unserializable truthy values', async ({ page }) => {
  await page.goto('/start');

  // DOM Element return value (very common in Playwright tests)
  const elHandle = await page.waitForFunction(() => document.querySelector('#late-el'));
  expect(elHandle).toBeTruthy();

  // Circular / unserializable truthy value (window) resolves without crashing
  const winHandle = await page.waitForFunction(() => window);
  let serErr = '';
  try {
    await winHandle.jsonValue();
  } catch (e) {
    serErr = String((e as Error).message);
  }
  expect(serErr).toContain('not JSON-serializable');
});

test('waitForFunction supports raf vs numeric polling and validates polling option', async ({ page }) => {
  await page.goto('/start');

  // Numeric polling interval (120ms) should run far fewer times than raf over ~350ms
  await page.evaluate(() => {
    (window as any).__pollCount = 0;
    (window as any).__doneNumeric = false;
    setTimeout(() => { (window as any).__doneNumeric = true; }, 320);
  });
  await page.waitForFunction(
    () => {
      (window as any).__pollCount += 1;
      return (window as any).__doneNumeric;
    },
    undefined,
    { polling: 120, timeout: 2000 }
  );
  const numericPolls = await page.evaluate(() => (window as any).__pollCount as number);
  expect(numericPolls).toBeGreaterThanOrEqual(2);
  expect(numericPolls).toBeLessThanOrEqual(6);

  // Explicit raf polling
  await page.evaluate(() => {
    (window as any).__rafDone = false;
    setTimeout(() => { (window as any).__rafDone = true; }, 80);
  });
  const rafHandle = await page.waitForFunction(() => (window as any).__rafDone, undefined, { polling: 'raf' });
  expect(await rafHandle.jsonValue()).toBe(true);

  // Invalid polling values reject immediately
  let nonPosErr = '';
  try {
    await page.waitForFunction(() => true, undefined, { polling: 0 });
  } catch (e) {
    nonPosErr = String((e as Error).message);
  }
  expect(nonPosErr).toContain('non-positive');

  let unknownErr = '';
  try {
    await page.waitForFunction(() => true, undefined, { polling: 'mutation' as any });
  } catch (e) {
    unknownErr = String((e as Error).message);
  }
  expect(unknownErr).toContain('Unknown polling option');
});

test('waitForFunction enforces timeout and propagates predicate exceptions immediately', async ({ page }) => {
  await page.goto('/start');

  // Timeout on persistently falsy predicate
  const t0 = Date.now();
  let timeoutErr = '';
  try {
    await page.waitForFunction(() => false, undefined, { timeout: 220 });
  } catch (e) {
    timeoutErr = String((e as Error).message);
  }
  const elapsed = Date.now() - t0;
  expect(timeoutErr).toContain('waitForFunction');
  expect(timeoutErr).toContain('220ms');
  expect(elapsed).toBeGreaterThanOrEqual(180);
  expect(elapsed).toBeLessThan(1500);

  // Timeout on hanging async predicate
  let hangErr = '';
  try {
    await page.waitForFunction(() => new Promise(() => {}), undefined, { timeout: 200 });
  } catch (e) {
    hangErr = String((e as Error).message);
  }
  expect(hangErr).toContain('200ms');

  // Sync exception rejects immediately (does not wait for timeout)
  const tErr = Date.now();
  let syncErr = '';
  try {
    await page.waitForFunction(() => {
      throw new Error('predicate-sync-boom');
    }, undefined, { timeout: 5000 });
  } catch (e) {
    syncErr = String((e as Error).message);
  }
  expect(syncErr).toContain('predicate-sync-boom');
  expect(Date.now() - tErr).toBeLessThan(2000);

  // Async rejection rejects immediately
  let asyncErr = '';
  try {
    await page.waitForFunction(async () => {
      throw new Error('predicate-async-boom');
    }, undefined, { timeout: 5000 });
  } catch (e) {
    asyncErr = String((e as Error).message);
  }
  expect(asyncErr).toContain('predicate-async-boom');
});

test('waitForFunction survives navigation and interleaves with concurrent actions', async ({ page }) => {
  // 1. Concurrent Promise.all with click does not deadlock
  await page.goto('/start');
  const [clickHandle] = await Promise.all([
    page.waitForFunction(() => ((window as any).__clicks ?? 0) >= 1, undefined, { timeout: 3000 }),
    page.locator('#inc').click(),
  ]);
  expect(await clickHandle.jsonValue()).toBe(true);

  // 2. Survives client-initiated full navigation
  await page.goto('/redirect');
  const navHandle = await page.waitForFunction(
    () => ((window as any).__stage === 'second-ready' ? (window as any).__stage : false),
    undefined,
    { timeout: 5000 }
  );
  expect(await navHandle.jsonValue()).toBe('second-ready');

  // 3. Survives link-click navigation in Promise.all
  await page.goto('/start');
  const [linkNavHandle] = await Promise.all([
    page.waitForFunction(
      () => ((window as any).__stage === 'second-ready' ? document.title : false),
      undefined,
      { timeout: 5000 }
    ),
    page.locator('#go-second').click(),
  ]);
  expect(await linkNavHandle.jsonValue()).toBe('Second');
});
"#;

#[test]
fn page_wait_for_function_end_to_end() {
    let base = start_server();
    let env = RunnerEnv::new("e2e", &base);
    env.write("tests/wait_for_function.spec.ts", WAIT_FN_SPEC);

    let report = env.test_json(&["tests/wait_for_function.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "waitForFunction resolves immediate, delayed, arg, string, and async predicates with JSHandle",
            "waitForFunction handles DOM elements and unserializable truthy values",
            "waitForFunction supports raf vs numeric polling and validates polling option",
            "waitForFunction enforces timeout and propagates predicate exceptions immediately",
            "waitForFunction survives navigation and interleaves with concurrent actions",
        ],
    );
}
