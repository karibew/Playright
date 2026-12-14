//! Acceptance tests for GitHub issue #47 (`ConsoleMessage.args()` and
//! `ConsoleMessage.location()`) across Chromium and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PAGE: &str = r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>Console Args & Location</title>
</head>
<body>
  <h1 id="heading">Console Test</h1>
  <script src="/app.js"></script>
</body>
</html>"##;

const APP_JS: &str = "// line 0\n\
function emitPrimitives() {\n\
  console.log('hello', 42, true, null, undefined);\n\
}\n\
function emitObjects() {\n\
  console.warn('payload', { a: 1, nested: { items: [2, 3] } }, [10, 'x']);\n\
}\n\
function emitErrorWithFn() {\n\
  console.error('fn-arg', function sampleFn() { return 1; });\n\
}\n\
window.emitPrimitives = emitPrimitives;\n\
window.emitObjects = emitObjects;\n\
window.emitErrorWithFn = emitErrorWithFn;\n";

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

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
                let raw_path = head.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                match path {
                    "/" => respond(&mut socket, "200 OK", "text/html; charset=utf-8", PAGE),
                    "/app.js" => respond(
                        &mut socket,
                        "200 OK",
                        "application/javascript; charset=utf-8",
                        APP_JS,
                    ),
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", "text/plain", "not found"),
                }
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
            "pr-console-{name}-{}-{id}",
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
        let projects: String = engines()
            .iter()
            .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}', baseURL: '{base}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  projects: [\n{projects}  ],\n}});\n"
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
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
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
                "no JSON report for {args:?}:\n{stdout}{}",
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

fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

fn assert_passed_on_all_engines(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == engine)
            {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(
        failures.is_empty(),
        "console message acceptance failures:\n{}",
        failures.join("\n")
    );
}

const CONSOLE_ARGS_LOCATION_SPEC: &str = r#"
import { test, expect } from '@crewkit/playright';
import type { ConsoleMessage } from '@crewkit/playright';

test('console message exposes primitive and object args and source location', async ({ page }) => {
  await page.goto('/');

  const received: ConsoleMessage[] = [];
  page.on('console', (msg) => {
    received.push(msg);
  });

  await page.evaluate(() => {
    (window as unknown as { emitPrimitives(): void }).emitPrimitives();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(1);
  const primMsg = received[0];
  expect(primMsg.type()).toBe('log');
  expect(primMsg.text()).toContain('hello');
  expect(primMsg.page() === page).toBe(true);

  const primArgs = primMsg.args();
  expect(primArgs.length).toBe(5);
  expect(await primArgs[0].jsonValue()).toBe('hello');
  expect(await primArgs[1].jsonValue()).toBe(42);
  expect(await primArgs[2].jsonValue()).toBe(true);
  expect(await primArgs[3].jsonValue()).toBeNull();
  expect(await primArgs[4].jsonValue()).toBeUndefined();
  expect(primArgs[0].toString()).toContain('hello');
  expect(await primArgs[1].evaluate((n: unknown) => (n as number) * 2)).toBe(84);

  const primLoc = primMsg.location();
  expect(primLoc.url).toContain('/app.js');
  expect(primLoc.lineNumber).toBe(2);
  expect(primLoc.columnNumber).toBeGreaterThanOrEqual(0);

  // Dispose handle and verify subsequent jsonValue throws
  await primArgs[0].dispose();
  let disposedThrew = false;
  try {
    await primArgs[0].jsonValue();
  } catch (err) {
    disposedThrew = /disposed/i.test(String(err));
  }
  expect(disposedThrew).toBe(true);

  await page.evaluate(() => {
    (window as unknown as { emitObjects(): void }).emitObjects();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(2);
  const objMsg = received[1];
  expect(objMsg.type()).toBe('warning');
  expect(objMsg.text()).toContain('payload');

  const objArgs = objMsg.args();
  expect(objArgs.length).toBe(3);
  expect(await objArgs[0].jsonValue()).toBe('payload');
  expect(await objArgs[1].jsonValue()).toEqual({ a: 1, nested: { items: [2, 3] } });
  expect(await objArgs[2].jsonValue()).toEqual([10, 'x']);

  const objLoc = objMsg.location();
  expect(objLoc.url).toContain('/app.js');
  expect(objLoc.lineNumber).toBe(5);

  await page.evaluate(() => {
    (window as unknown as { emitErrorWithFn(): void }).emitErrorWithFn();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(3);
  const errMsg = received[2];
  expect(errMsg.type()).toBe('error');
  const errArgs = errMsg.args();
  expect(errArgs.length).toBe(2);
  expect(await errArgs[0].jsonValue()).toBe('fn-arg');
  expect(errArgs[1].toString().length).toBeGreaterThan(0);
  const errLoc = errMsg.location();
  expect(errLoc.url).toContain('/app.js');
  expect(errLoc.lineNumber).toBe(8);
});
"#;

#[test]
fn test_console_message_args_and_location() {
    let base = start_server();
    let env = RunnerEnv::new("47", &base);
    env.write("tests/console-args-location.spec.ts", CONSOLE_ARGS_LOCATION_SPEC);
    let report = env.test_json(&["tests/console-args-location.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &["console message exposes primitive and object args and source location"],
    );
}
